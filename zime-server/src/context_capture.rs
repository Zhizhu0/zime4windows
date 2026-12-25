use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{BOOL, Interface};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation6, IUIAutomationElement, IUIAutomationTextPattern,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
    TextUnit_Paragraph, TreeScope_Children, TreeScope_Descendants,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_IsOffscreenPropertyId, UIA_ListItemControlTypeId,
    UIA_NamePropertyId, UIA_TextControlTypeId, UIA_TextPatternId, UIA_TreeItemControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetLayeredWindowAttributes,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use zime_runtime::logger::log_line;
use zime_runtime::PageElement;

use crate::session::SharedEngine;

const MAX_CHARS: usize = 32_000;
const MAX_ELEMENT_CHARS: usize = 4_096;
const MAX_HOTWORDS: usize = 360;
const MAX_VISIBLE_WINDOWS: usize = 6;
const FG_TICK_BUDGET_MS: u128 = 160;
const MAX_BG_SCAN_BUDGET_MS: u128 = 220;
const MAX_BFS_DEPTH: u8 = 40;
const MAX_CONTAINERS_PER_TICK_FG: usize = 160;
const MAX_CONTAINERS_PER_TICK_BG: usize = 64;
const MAX_FRONTIER_SIZE: usize = 4_096;
const MAX_SEEN_KEYS_PER_WIN: usize = 8_192;
const MIN_VISIBLE_WIN_AREA: i64 = 2_500; // ~50x50 px uncovered
const MIN_SUBRECT_DIM: i32 = 12;
const MAX_VISIBLE_SUBRECTS: usize = 32;
const POLL_TICK_MS: u64 = 600;
const INCREMENTAL_CONTINUE_MS: u64 = 250;
const EXPLICIT_MIN_GAP_MS: u128 = 1800;
const IDLE_RESCAN_MS: u128 = 3000;
const SLOW_SCAN_COOLDOWN_MS: u128 = 4500;

#[derive(Debug, Clone)]
struct VisibleWindow {
    hwnd: HWND,
    class_name: String,
    title: String,
    /// Window frame clipped to its monitor's visible bounds.
    win_rect: RECT,
    /// Portions of `win_rect` not occluded by higher Z-order opaque windows.
    visible_rects: Vec<RECT>,
    is_foreground: bool,
}

fn is_chromium_or_browser_class(cls: &str) -> bool {
    cls.starts_with("Chrome_WidgetWin") || cls == "MozillaWindowClass"
}

fn hash_mix(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
    *h ^= 0xff;
    *h = h.wrapping_mul(0x100000001b3);
}

fn hash_window_topology(windows: &[VisibleWindow]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for w in windows {
        hash_mix(&mut h, &(w.hwnd.0 as usize).to_le_bytes());
        hash_mix(&mut h, w.title.as_bytes());
        hash_mix(&mut h, &w.win_rect.left.to_le_bytes());
        hash_mix(&mut h, &w.win_rect.top.to_le_bytes());
        hash_mix(&mut h, &w.win_rect.right.to_le_bytes());
        hash_mix(&mut h, &w.win_rect.bottom.to_le_bytes());
        hash_mix(&mut h, &[w.is_foreground as u8]);
    }
    h
}

#[allow(dead_code)]
fn hash_context_payload(win_sig: u64, collected: &str, hotwords: &[String]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    hash_mix(&mut h, &win_sig.to_le_bytes());
    hash_mix(&mut h, collected.as_bytes());
    for hw in hotwords {
        hash_mix(&mut h, hw.as_bytes());
    }
    h
}

#[inline]
pub(crate) fn rect_intersect(a: RECT, b: RECT) -> Option<RECT> {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    if right > left && bottom > top {
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    } else {
        None
    }
}

#[inline]
pub(crate) fn rect_area(r: RECT) -> i64 {
    let w = (r.right - r.left).max(0) as i64;
    let h = (r.bottom - r.top).max(0) as i64;
    w * h
}

/// Subtract opaque occluder `cut` from `base`, pushing up to 4 non-overlapping remaining pieces.
fn subtract_rect(base: RECT, cut: RECT, out: &mut Vec<RECT>) {
    let Some(ov) = rect_intersect(base, cut) else {
        out.push(base);
        return;
    };
    let push_if_valid = |r: RECT, out: &mut Vec<RECT>| {
        if r.right - r.left >= MIN_SUBRECT_DIM && r.bottom - r.top >= MIN_SUBRECT_DIM {
            out.push(r);
        }
    };
    // Top strip
    if ov.top > base.top {
        push_if_valid(
            RECT {
                left: base.left,
                top: base.top,
                right: base.right,
                bottom: ov.top,
            },
            out,
        );
    }
    // Bottom strip
    if ov.bottom < base.bottom {
        push_if_valid(
            RECT {
                left: base.left,
                top: ov.bottom,
                right: base.right,
                bottom: base.bottom,
            },
            out,
        );
    }
    // Left middle strip
    if ov.left > base.left {
        push_if_valid(
            RECT {
                left: base.left,
                top: ov.top,
                right: ov.left,
                bottom: ov.bottom,
            },
            out,
        );
    }
    // Right middle strip
    if ov.right < base.right {
        push_if_valid(
            RECT {
                left: ov.right,
                top: ov.top,
                right: base.right,
                bottom: ov.bottom,
            },
            out,
        );
    }
}

/// Subtract all higher Z-order opaque window rectangles from `base`.
pub(crate) fn subtract_occluders(base: RECT, occluders: &[RECT]) -> Vec<RECT> {
    let mut rects = vec![base];
    for &occ in occluders {
        if rects.is_empty() {
            break;
        }
        let mut next = Vec::with_capacity(rects.len() + 4);
        for r in rects {
            subtract_rect(r, occ, &mut next);
        }
        if next.len() > MAX_VISIBLE_SUBRECTS {
            next.sort_unstable_by(|a, b| rect_area(*b).cmp(&rect_area(*a)));
            next.truncate(MAX_VISIBLE_SUBRECTS);
        }
        rects = next;
    }
    rects
}

/// Returns true iff `elem_rc` has valid positive dimensions, actually lies inside `win_rect`
/// (rejecting scrolled-out / clipped off-window elements), AND has visible uncovered area in
/// `visible_rects` (rejecting elements covered by higher Z-order windows in front).
pub(crate) fn is_element_visible_in_window(
    elem_rc: RECT,
    win_rect: RECT,
    visible_rects: &[RECT],
) -> bool {
    let ew = elem_rc.right - elem_rc.left;
    let eh = elem_rc.bottom - elem_rc.top;
    if ew < 2 || eh < 2 {
        return false;
    }
    let Some(clipped) = rect_intersect(elem_rc, win_rect) else {
        return false;
    };
    let elem_area = (ew as i64) * (eh as i64);
    let clipped_area = rect_area(clipped);
    if clipped_area <= 0 {
        return false;
    }
    // Reject elements that are mostly scrolled outside the window bounds
    let in_window = clipped_area * 100 >= elem_area * 35
        || (clipped.right - clipped.left >= 16
            && clipped.bottom - clipped.top >= 12
            && clipped_area >= 400);
    if !in_window {
        return false;
    }

    let uncovered_area: i64 = visible_rects
        .iter()
        .filter_map(|&vr| rect_intersect(clipped, vr))
        .map(rect_area)
        .sum();
    uncovered_area > 0 && (uncovered_area * 100 >= clipped_area * 25 || uncovered_area >= 400)
}

fn largest_uncovered_intersection(target: RECT, visible_rects: &[RECT]) -> Option<RECT> {
    visible_rects
        .iter()
        .filter_map(|&vr| rect_intersect(target, vr))
        .max_by_key(|&r| rect_area(r))
}

fn is_shell_or_noncontent_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "IME"
            | "MSCTFIME UI"
            | "CiceroUIWndFrame"
            | "tooltips_class32"
            | "EdgeUiInputTopWndClass"
            | "NativeHWNDHost"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
            | "TaskListThumbnailWnd"
    )
}

fn is_taskbar_class(cls: &str) -> bool {
    matches!(cls, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

fn get_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr.is_ok() && cloaked != 0
}

fn get_visible_window_frame(hwnd: HWND) -> Option<RECT> {
    let mut rc = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            || GetWindowRect(hwnd, &mut rc).is_ok()
    };
    if !ok || (rc.right - rc.left) <= 24 || (rc.bottom - rc.top) <= 24 {
        return None;
    }
    // Clip to the monitor containing this window so completely off-screen windows are excluded
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
    if hmon.0.is_null() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { !GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        return None;
    }
    rect_intersect(rc, mi.rcMonitor)
}

struct EnumState {
    fg_hwnd: HWND,
    my_pid: u32,
    occluders: Vec<RECT>,
    windows: Vec<VisibleWindow>,
}

unsafe extern "system" fn enum_visible_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);

    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == state.my_pid {
        return BOOL(1);
    }

    if is_window_cloaked(hwnd) {
        return BOOL(1);
    }

    let cls = get_window_class(hwnd);
    if is_taskbar_class(&cls) {
        if let Some(rc) = get_visible_window_frame(hwnd) {
            state.occluders.push(rc);
        }
        return BOOL(1);
    }
    if is_shell_or_noncontent_class(&cls) {
        return BOOL(1);
    }

    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    let is_fg = hwnd == state.fg_hwnd;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && !is_fg {
        return BOOL(1);
    }

    let mut is_opaque = (ex_style & WS_EX_TRANSPARENT.0) == 0;
    if (ex_style & WS_EX_LAYERED.0) != 0 {
        let mut cr = COLORREF(0);
        let mut alpha: u8 = 255;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hwnd, Some(&mut cr), Some(&mut alpha), Some(&mut flags))
            .is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
        {
            if alpha == 0 {
                return BOOL(1);
            }
            if alpha < 235 {
                is_opaque = false;
            }
        } else {
            // Per-pixel layered windows (e.g. non-rectangular overlays) should not occlude behind
            is_opaque = false;
        }
    }

    let Some(clipped_rect) = get_visible_window_frame(hwnd) else {
        return BOOL(1);
    };

    let title = get_window_title(hwnd);
    if title.contains("ZIME 输入法设置") || title.contains("ZIME 软键盘") {
        return BOOL(1);
    }

    // Skip untitled non-foreground helper windows (splash / phantom overlay frames) BEFORE
    // adding to `state.occluders`, so transparent/DirectComposition fullscreen overlays without
    // a title can never occlude and drop the user's real foreground window.
    if title.is_empty() && !is_fg {
        return BOOL(1);
    }

    let mut visible_rects = subtract_occluders(clipped_rect, &state.occluders);
    let mut visible_area: i64 = visible_rects.iter().map(|&r| rect_area(r)).sum();

    if is_opaque {
        state.occluders.push(clipped_rect);
    }

    if visible_area < MIN_VISIBLE_WIN_AREA {
        if is_fg {
            // The active foreground window receiving user input must never be completely
            // discarded due to an unrecognized fullscreen topmost overlay (e.g. watermark/HUD).
            visible_rects = vec![clipped_rect];
            visible_area = rect_area(clipped_rect);
        }
        if visible_area < MIN_VISIBLE_WIN_AREA {
            return BOOL(1);
        }
    }

    state.windows.push(VisibleWindow {
        hwnd,
        class_name: cls,
        title,
        win_rect: clipped_rect,
        visible_rects,
        is_foreground: is_fg,
    });

    BOOL(1)
}

/// Enumerate all visible, non-minimized, non-cloaked, non-occluded top-level windows in Z-order,
/// placing the foreground window first so focused-window hotwords win priority.
fn enumerate_visible_windows(fg_hwnd: HWND) -> Vec<VisibleWindow> {
    let mut state = EnumState {
        fg_hwnd,
        my_pid: std::process::id(),
        occluders: Vec::with_capacity(16),
        windows: Vec::with_capacity(8),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_visible_windows_proc),
            LPARAM(&mut state as *mut EnumState as isize),
        );
    }
    if let Some(fg_idx) = state.windows.iter().position(|w| w.is_foreground) {
        if fg_idx > 0 {
            let fg_win = state.windows.remove(fg_idx);
            state.windows.insert(0, fg_win);
        }
    }
    state.windows.truncate(MAX_VISIBLE_WINDOWS);
    state.windows
}

/// High-speed non-blocking background collector using Windows UI Automation:
/// 1. Enumerates ALL visible top-level windows in Z-order (foreground first), automatically excluding
///    invisible, minimized (`IsIconic`), UWP/virtual-desktop cloaked (`DWMWA_CLOAKED`), off-screen,
///    and fully occluded background windows behind opaque windows in front.
/// 2. Strictly excludes content outside each window's visible bounds (and covered regions):
///    - For `Document` controls, uses `IUIAutomationTextPattern::GetVisibleRanges()` (with
///      `RangeFromPoint` viewport fallback) instead of reading scrolled-out off-window text.
///    - For `FindAllBuildCache(IsOffscreen == false)`, verifies every element's `BoundingRectangle`
///      intersects the window frame AND uncovered visible sub-rectangles.
/// 3. Tracks visible-window topology changes (switching/moving/minimizing/restoring windows) AND
///    periodic idle screen updates with FNV-1a content deduplication.
pub struct ContextCapturer {
    tx: SyncSender<bool>,
}

struct WindowScanCursor {
    title: String,
    frontier: VecDeque<(IUIAutomationElement, u8, u64)>,
    seen_keys: HashSet<u64>,
    sweep_complete: bool,
    has_started: bool,
}

impl WindowScanCursor {
    fn new(title: String) -> Self {
        Self {
            title,
            frontier: VecDeque::new(),
            seen_keys: HashSet::new(),
            sweep_complete: false,
            has_started: false,
        }
    }

    fn reset(&mut self, title: String) {
        self.title = title;
        self.frontier.clear();
        self.seen_keys.clear();
        self.sweep_complete = false;
        self.has_started = false;
    }
}

impl ContextCapturer {
    pub fn start(engine: SharedEngine) -> Self {
        let (tx, rx) = mpsc::sync_channel::<bool>(1);
        thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let uia: Option<IUIAutomation> = unsafe {
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
                };
                if let Some(ref auto) = uia {
                    // Bound cross-process UIA COM timeouts so sluggish apps can never hang capture!
                    if let Ok(auto6) = auto.cast::<IUIAutomation6>() {
                        unsafe {
                            let _ = auto6.SetConnectionTimeout(250);
                            let _ = auto6.SetTransactionTimeout(350);
                        }
                    }
                } else {
                    log_line("CTX-UIA", "WARNING: CoCreateInstance(CUIAutomation) failed");
                }

                let mut last_fg_hwnd: isize = 0;
                let mut last_win_sig: u64 = 0;
                let mut last_scan: Option<Instant> = None;
                let mut last_elapsed_ms: u128 = 0;
                let mut pending_rescan = false;
                let mut has_incomplete_frontier = false;
                let mut win_cursors: HashMap<isize, WindowScanCursor> = HashMap::new();

                loop {
                    let wait_ms = if has_incomplete_frontier {
                        INCREMENTAL_CONTINUE_MS
                    } else {
                        POLL_TICK_MS
                    };
                    let (triggered, force) = match rx.recv_timeout(Duration::from_millis(wait_ms)) {
                        Ok(f) => (true, f),
                        Err(mpsc::RecvTimeoutError::Timeout) => (false, false),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    // Snapshot state and Arcs briefly, then RELEASE the lock before UIA/ingestion!
                    let snap = engine.lock().ok().map(|mgr| mgr.context_capture_snapshot());
                    let Some((
                        enabled,
                        composing,
                        watch_active,
                        recently_typing,
                        has_left_ctx,
                        engine_arc,
                        ctx_mgr,
                    )) = snap
                    else {
                        continue;
                    };

                    if !enabled {
                        continue;
                    }
                    if composing {
                        if triggered {
                            pending_rescan = true;
                        }
                        continue;
                    }
                    if !triggered && !pending_rescan && !has_incomplete_frontier && !watch_active {
                        continue;
                    }

                    let fg = unsafe { GetForegroundWindow() };
                    if fg.0.is_null() {
                        continue;
                    }
                    let fg_title = get_window_title(fg);
                    if fg_title.contains("ZIME 输入法设置") || fg_title.contains("ZIME 软键盘") {
                        continue;
                    }

                    let visible_wins = enumerate_visible_windows(fg);
                    if visible_wins.is_empty() {
                        continue;
                    }

                    let fg_hwnd_val = fg.0 as isize;
                    let fg_switched = fg_hwnd_val != last_fg_hwnd;
                    let win_sig = hash_window_topology(&visible_wins);
                    let now = Instant::now();
                    let elapsed_since_last = last_scan
                        .map(|prev| now.saturating_duration_since(prev).as_millis())
                        .unwrap_or(u128::MAX);
                    let topology_changed = win_sig != last_win_sig;

                    if !force && !fg_switched && !topology_changed && recently_typing {
                        if triggered {
                            pending_rescan = true;
                        }
                        continue;
                    }

                    let adaptive_floor = if last_elapsed_ms > 250 {
                        SLOW_SCAN_COOLDOWN_MS
                    } else {
                        0
                    };
                    let should_scan = if force || fg_switched || topology_changed {
                        true
                    } else if has_incomplete_frontier {
                        elapsed_since_last >= INCREMENTAL_CONTINUE_MS as u128
                    } else if triggered || pending_rescan {
                        elapsed_since_last >= EXPLICIT_MIN_GAP_MS.max(adaptive_floor)
                    } else {
                        elapsed_since_last >= IDLE_RESCAN_MS.max(adaptive_floor)
                    };

                    if !should_scan {
                        continue;
                    }
                    pending_rescan = false;

                    // Prune cursors for closed/hidden windows
                    let active_hwnds: HashSet<isize> =
                        visible_wins.iter().map(|w| w.hwnd.0 as isize).collect();
                    win_cursors.retain(|k, _| active_hwnds.contains(k));
                    if fg_switched {
                        win_cursors.clear();
                    }

                    let t0 = Instant::now();
                    let mut delta_elements: Vec<PageElement> = Vec::new();
                    let mut extra_hotwords_set: HashSet<String> = HashSet::new();
                    let mut extra_hotwords: Vec<String> = Vec::new();
                    let mut uia_left = String::new();
                    let mut total_new_elems = 0usize;
                    let mut total_skipped_elems = 0usize;
                    let mut total_doc_chars = 0usize;
                    let mut scanned_wins = 0usize;
                    let mut any_incomplete = false;

                    let continuing_frontier = !force
                        && !fg_switched
                        && !topology_changed
                        && has_incomplete_frontier
                        && elapsed_since_last < IDLE_RESCAN_MS.max(adaptive_floor);

                    if let Some(ref auto) = uia {
                        for (idx, win) in visible_wins.iter().enumerate() {
                            if idx > 0 && t0.elapsed().as_millis() >= MAX_BG_SCAN_BUDGET_MS {
                                any_incomplete = true;
                                break;
                            }
                            let key = win.hwnd.0 as isize;
                            let cursor = win_cursors
                                .entry(key)
                                .or_insert_with(|| WindowScanCursor::new(win.title.clone()));
                            // Reset window cursor if window title changed (e.g. switched browser tab)
                            if cursor.title != win.title {
                                cursor.reset(win.title.clone());
                            }
                            // When continuing an incomplete multi-tick sweep, don't restart
                            // windows that already finished their sweep — let unfinished windows
                            // finish first so they are never starved!
                            if continuing_frontier && cursor.has_started && cursor.sweep_complete {
                                continue;
                            }
                            let win_budget_ms = if win.is_foreground {
                                FG_TICK_BUDGET_MS
                            } else {
                                MAX_BG_SCAN_BUDGET_MS
                            };
                            let res = collect_visible_window_incremental(
                                auto,
                                win,
                                cursor,
                                has_left_ctx,
                                t0,
                                win_budget_ms,
                                &mut delta_elements,
                                &mut extra_hotwords_set,
                                &mut extra_hotwords,
                            );
                            if win.is_foreground && uia_left.is_empty() {
                                uia_left = res.uia_left;
                            }
                            total_new_elems += res.new_count;
                            total_skipped_elems += res.skipped_count;
                            total_doc_chars += res.doc_chars;
                            if !cursor.sweep_complete {
                                any_incomplete = true;
                            }
                            scanned_wins += 1;
                        }
                    }

                    // Include visible window titles as low-cost elements
                    for win in &visible_wins {
                        if !win.title.is_empty() {
                            let mut th = 0xcbf29ce484222325u64;
                            hash_mix(&mut th, b"title:");
                            hash_mix(&mut th, &(win.hwnd.0 as usize).to_le_bytes());
                            delta_elements.push(PageElement {
                                id: th,
                                text: win.title.clone(),
                                is_chrome: false,
                            });
                            extract_short_hotwords_from_text(
                                &win.title,
                                &mut extra_hotwords_set,
                                &mut extra_hotwords,
                                false,
                            );
                        }
                    }

                    // Discard if foreground window changed mid-scan
                    let current_fg = unsafe { GetForegroundWindow() };
                    if current_fg != fg {
                        pending_rescan = true;
                        continue;
                    }

                    let elapsed_ms = t0.elapsed().as_millis();
                    last_elapsed_ms = elapsed_ms;
                    last_fg_hwnd = fg_hwnd_val;
                    last_win_sig = win_sig;
                    last_scan = Some(Instant::now());
                    has_incomplete_frontier = any_incomplete;

                    // Lock-free incremental ContextIndex update OUTSIDE the typing lock!
                    let scope_key = fg_hwnd_val as u64;
                    let replace_ctx = fg_switched;
                    let ingest_report = if replace_ctx
                        || !delta_elements.is_empty()
                        || !extra_hotwords.is_empty()
                    {
                        ctx_mgr.ingest_page_elements(
                            scope_key,
                            &delta_elements,
                            &extra_hotwords,
                            replace_ctx,
                            &engine_arc,
                        )
                    } else {
                        Default::default()
                    };

                    if !uia_left.is_empty() {
                        if let Ok(mgr) = engine.lock() {
                            mgr.update_left_from_uia_if_idle(&uia_left);
                        }
                    }

                    if ingest_report.ingested_elements > 0 || replace_ctx {
                        let ctx_snap = ctx_mgr.snapshot();
                        let (src_chars, hw_cnt, zh, en, num, bi) = ctx_snap.stats();
                        let win_names: String = visible_wins
                            .iter()
                            .take(scanned_wins.max(1))
                            .map(|w| truncate_chars(&w.title, 20))
                            .collect::<Vec<_>>()
                            .join(" | ");
                        log_line(
                            "CTX-UIA",
                            &format!(
                                "inc wins={}/{} [{}] new={} skip_uia={} skip_pref={} doc_chars={} more={} elapsed={}ms chars={} hotwords={} (zh={} en={} num={} bi={})",
                                scanned_wins,
                                visible_wins.len(),
                                win_names,
                                total_new_elems,
                                total_skipped_elems,
                                ingest_report.skipped_prefix,
                                total_doc_chars,
                                any_incomplete,
                                elapsed_ms,
                                src_chars,
                                hw_cnt,
                                zh,
                                en,
                                num,
                                bi,
                            ),
                        );
                    }
                }

                unsafe {
                    CoUninitialize();
                }
            }));
            if let Err(payload) = res {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                log_line("CTX-UIA", &format!("ERROR: ContextCapturer panicked: {}", msg));
            }
        });
        Self { tx }
    }

    pub fn trigger(&self, force: bool) {
        let _ = self.tx.try_send(force);
    }
}

struct CaptureResult {
    uia_left: String,
    new_count: usize,
    skipped_count: usize,
    doc_chars: usize,
}

fn is_cjk(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
}

fn is_ui_boilerplate(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "file" | "edit" | "view" | "window" | "help" | "selection" | "terminal" | "run" | "go"
            | "explore" | "playground" | "history" | "build" | "gallery" | "manage" | "dashboard"
            | "sidebar" | "settings" | "workspace" | "automations" | "search" | "close" | "cancel"
            | "restore" | "minimize" | "maximize" | "system" | "reload" | "refresh" | "forward"
            | "submit" | "send" | "copy" | "paste" | "more" | "menu" | "home" | "back" | "next"
            | "beta" | "new" | "open" | "save" | "delete" | "share" | "profile" | "account"
            | "sign" | "login" | "logout" | "google" | "chrome" | "edge" | "microsoft"
            | "antigravity" | "workbuddy" | "qq"
    ) || matches!(
        s,
        "发送" | "取消" | "确定" | "关闭" | "最小化" | "最大化" | "还原" | "搜索"
            | "消息" | "联系人" | "更多" | "设置" | "表情" | "截图" | "文件" | "图片"
            | "语音" | "视频" | "窗口" | "菜单" | "收藏" | "空间" | "群聊" | "好友"
            | "置顶" | "删除" | "复制" | "粘贴" | "撤回" | "回复" | "转发" | "引用"
            | "在线" | "离线" | "忙碌" | "隐身" | "输入" | "换行" | "清空" | "编辑"
            | "查看" | "帮助" | "历史记录" | "聊天记录" | "全体成员" | "群公告"
            | "发现应用" | "新建任务" | "定时任务" | "资料库" | "助理" | "发现"
            | "最近" | "昨天" | "今天" | "前天" | "开始" | "任务栏" | "已固定"
            | "显示桌面" | "设置及其他" | "显示隐藏的图标" | "运行中的应用程序"
            | "顶部" | "客服" | "小窗" | "展开" | "收起" | "点赞" | "投币" | "关注"
            | "粉丝" | "动态" | "弹幕" | "热门" | "最新" | "热评" | "举报" | "分享"
    )
}

fn push_hotword(cand: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    if out.len() >= MAX_HOTWORDS {
        return;
    }
    let s = cand.trim();
    if s.is_empty() || is_ui_boilerplate(s) {
        return;
    }
    let char_count = s.chars().count();
    let cjk_count = s.chars().filter(|&c| is_cjk(c)).count();
    let ascii_alpha = s.chars().filter(|c| c.is_ascii_alphabetic()).count();
    let ascii_digit = s.chars().filter(|c| c.is_ascii_digit()).count();
    let space_count = s.chars().filter(|&c| c == ' ').count();
    let has_double_space = s.contains("  ");

    let ok_cjk = (2..=12).contains(&cjk_count)
        && !has_double_space
        && s.chars().all(|c| is_cjk(c) || c == ' ');

    let ok_en = (2..=32).contains(&char_count)
        && ascii_alpha >= 2
        && space_count <= 3
        && !has_double_space
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ' ');

    let ok_mixed = cjk_count >= 1
        && (ascii_alpha + ascii_digit) >= 1
        && (2..=20).contains(&char_count)
        && space_count <= 3
        && !has_double_space
        && s.chars()
            .all(|c| is_cjk(c) || c.is_ascii_alphanumeric() || c == ' ');

    if (ok_cjk || ok_en || ok_mixed) && seen.insert(s.to_string()) {
        out.push(s.to_string());
        if ok_cjk || ok_en {
            return;
        }
    }

    if cjk_count >= 2 && char_count <= 32 {
        let mut run = String::new();
        for ch in s.chars() {
            if is_cjk(ch) {
                run.push(ch);
            } else {
                let rlen = run.chars().count();
                if (2..=12).contains(&rlen) && !is_ui_boilerplate(&run) && seen.insert(run.clone()) {
                    out.push(run.clone());
                    if out.len() >= MAX_HOTWORDS {
                        return;
                    }
                }
                run.clear();
            }
        }
        let rlen = run.chars().count();
        if (2..=12).contains(&rlen) && !is_ui_boilerplate(&run) && seen.insert(run.clone()) {
            out.push(run);
        }
    }
}

fn extract_short_hotwords_from_text(
    text: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
    reverse_order: bool,
) {
    let lines: Vec<&str> = text.split(['\r', '\n', '\u{FFFC}', '\t']).collect();
    let iter_fn = |line: &str, seen: &mut HashSet<String>, out: &mut Vec<String>| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let stripped = trimmed.trim_matches(|c: char| {
            matches!(
                c,
                ' ' | '：' | ':' | '·' | '|' | '-' | '(' | ')' | '（' | '）' | '[' | ']'
            )
        });
        push_hotword(stripped, seen, out);
        for seg in stripped.split(['—', '–', '|', '/', '：', ',', '，', '。']) {
            let s = seg.trim();
            let clen = s.chars().count();
            if (2..=28).contains(&clen) {
                push_hotword(s, seen, out);
            }
            for tok in s.split(' ') {
                let t = tok.trim();
                let tlen = t.chars().count();
                if (2..=16).contains(&tlen) {
                    push_hotword(t, seen, out);
                }
            }
        }
    };

    if reverse_order {
        for line in lines.into_iter().rev() {
            if out.len() >= MAX_HOTWORDS {
                break;
            }
            iter_fn(line, seen, out);
        }
    } else {
        for line in lines {
            if out.len() >= MAX_HOTWORDS {
                break;
            }
            iter_fn(line, seen, out);
        }
    }
}

fn clean_uia_left(raw: &str) -> String {
    let after_obj = raw.rsplit('\u{FFFC}').next().unwrap_or(raw);
    let after_nl = after_obj.rsplit(['\r', '\n']).next().unwrap_or(after_obj);
    let after_gap = after_nl.rsplit("   ").next().unwrap_or(after_nl);
    after_gap
        .trim_matches(|c: char| c == '\u{200B}' || c == '\u{FEFF}' || c.is_whitespace())
        .to_string()
}

fn truncate_chars(s: &str, max_c: usize) -> String {
    let cleaned = s.replace(['\r', '\n'], " ");
    if cleaned.chars().count() <= max_c {
        cleaned
    } else {
        let head: String = cleaned.chars().take(max_c).collect();
        format!("{}…", head)
    }
}

#[allow(dead_code)]
fn truncate_tail(s: &str, max_c: usize) -> String {
    let cleaned = s.replace(['\r', '\n'], " ");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_c {
        cleaned
    } else {
        let tail: String = chars[chars.len() - max_c..].iter().collect();
        format!("…{}", tail)
    }
}

fn get_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn is_password_element(elem: &IUIAutomationElement) -> bool {
    unsafe { elem.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) }
}

fn extract_focused_left(elem: &IUIAutomationElement) -> String {
    if is_password_element(elem) {
        return String::new();
    }
    unsafe {
        let Ok(unk) = elem.GetCurrentPattern(UIA_TextPatternId) else {
            return String::new();
        };
        let Ok(tp) = unk.cast::<IUIAutomationTextPattern>() else {
            return String::new();
        };
        let Ok(sel_arr) = tp.GetSelection() else {
            return String::new();
        };
        if sel_arr.Length().unwrap_or(0) <= 0 {
            return String::new();
        }
        let Ok(sel_range) = sel_arr.GetElement(0) else {
            return String::new();
        };

        if let Ok(lr) = sel_range.Clone() {
            let _ = lr.MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                &sel_range,
                TextPatternRangeEndpoint_Start,
            );
            let moved = lr
                .MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -48)
                .unwrap_or(0);
            if moved < 0 {
                if let Ok(bstr) = lr.GetText(48) {
                    return clean_uia_left(&bstr.to_string());
                }
            }
        }
        String::new()
    }
}

/// Read ONLY the text currently visible inside a `Document` control's viewport & uncovered window area.
/// Only called as a fallback when `FindAllBuildCache` yields `< 3` visible child UIA elements
/// (e.g. Windows 11 Notepad / RichEdit / Word), avoiding Chromium/Electron's slow synchronous
/// `GetVisibleRanges()` layout stall (~950ms on browser UI thread)!
fn read_visible_document_text(
    doc: &IUIAutomationElement,
    win_rect: RECT,
    visible_rects: &[RECT],
) -> Option<String> {
    unsafe {
        let doc_rc = doc.CurrentBoundingRectangle().ok().unwrap_or(win_rect);
        let doc_clipped = rect_intersect(doc_rc, win_rect)?;
        let main_vis = largest_uncovered_intersection(doc_clipped, visible_rects)?;

        let unk = doc.GetCurrentPattern(UIA_TextPatternId).ok()?;
        let tp = unk.cast::<IUIAutomationTextPattern>().ok()?;

        // 1. Primary path: UIA GetVisibleRanges() capped at 8 ranges (instant <10ms on RichEdit/Notepad)
        if let Ok(ranges) = tp.GetVisibleRanges() {
            let len = ranges.Length().unwrap_or(0).max(0) as usize;
            if len > 0 {
                let mut combined = String::new();
                for i in 0..len.min(8) {
                    if combined.len() >= 14_000 {
                        break;
                    }
                    if let Ok(r) = ranges.GetElement(i as i32) {
                        if let Ok(bstr) = r.GetText(12_000) {
                            let s = bstr.to_string();
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                if !combined.is_empty() {
                                    combined.push('\n');
                                }
                                combined.push_str(trimmed);
                            }
                        }
                    }
                }
                if !combined.is_empty() {
                    return Some(combined);
                }
            }
        }

        // 2. Caret-anchored surrounding paragraphs fallback (crucial for Microsoft Word Print Layout
        //    where `_WwG` side margins are gray background outside the page, or when GetVisibleRanges
        //    returns empty on some Office builds).
        if let Ok(sel_arr) = tp.GetSelection() {
            if sel_arr.Length().unwrap_or(0) > 0 {
                if let Ok(sel_range) = sel_arr.GetElement(0) {
                    if let Ok(para_span) = sel_range.Clone() {
                        let _ = para_span.MoveEndpointByUnit(
                            TextPatternRangeEndpoint_Start,
                            TextUnit_Paragraph,
                            -12,
                        );
                        let _ = para_span.MoveEndpointByUnit(
                            TextPatternRangeEndpoint_End,
                            TextUnit_Paragraph,
                            12,
                        );
                        if let Ok(bstr) = para_span.GetText(12_000) {
                            let txt = bstr.to_string();
                            if !txt.trim().is_empty() {
                                return Some(txt);
                            }
                        }
                    }
                }
            }
        }

        // 3. Viewport-bounded fallback: RangeFromPoint(top-left .. bottom-right) of uncovered doc rect
        let w = main_vis.right - main_vis.left;
        let h = main_vis.bottom - main_vis.top;
        if w >= 20 && h >= 20 {
            let inset_x = (w / 4).clamp(16, 180);
            let inset_y = (h / 10).clamp(8, 32);
            let tl = POINT {
                x: main_vis.left + inset_x,
                y: main_vis.top + inset_y,
            };
            let br = POINT {
                x: main_vis.right - inset_x,
                y: main_vis.bottom - inset_y,
            };
            if let (Ok(r_start), Ok(r_end)) = (tp.RangeFromPoint(tl), tp.RangeFromPoint(br)) {
                if let Ok(span) = r_start.Clone() {
                    let _ = span.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        &r_end,
                        TextPatternRangeEndpoint_End,
                    );
                    if let Ok(bstr) = span.GetText(12_000) {
                        let txt = bstr.to_string();
                        if !txt.trim().is_empty() {
                            return Some(txt);
                        }
                    }
                }
            }
        }

        None
    }
}

/// Bounded, time-budgeted incremental BFS over UIA `TreeScope_Children`:
/// - Never issues a monolithic `FindAllBuildCache(TreeScope_Descendants, ...)` that blocks/times out
///   on element-heavy pages (Chrome/Electron/VS Code/chat apps with thousands of DOM nodes).
/// - Skips offscreen subtrees immediately (`CachedIsOffscreen == true`).
/// - Skips identical already-parsed elements via `cursor.seen_keys`, and pauses cleanly on time
///   budget so the next tick resumes directly from the unparsed `cursor.frontier`!
#[allow(clippy::too_many_arguments)]
fn collect_visible_window_incremental(
    uia: &IUIAutomation,
    win: &VisibleWindow,
    cursor: &mut WindowScanCursor,
    has_left_ctx: bool,
    t0: Instant,
    win_budget_ms: u128,
    out_elements: &mut Vec<PageElement>,
    hw_seen: &mut HashSet<String>,
    extra_hotwords: &mut Vec<String>,
) -> CaptureResult {
    let mut uia_left = String::new();
    let mut new_count = 0usize;
    let mut skipped_count = 0usize;
    let mut doc_chars = 0usize;

    unsafe {
        let win_root = uia.ElementFromHandle(win.hwnd).ok();

        if let Some(ref root) = win_root {
            if cursor.seen_keys.len() > MAX_SEEN_KEYS_PER_WIN {
                cursor.seen_keys.clear();
            }
            if !cursor.has_started || (cursor.sweep_complete && cursor.frontier.is_empty()) {
                let mut root_hash = 0xcbf29ce484222325u64;
                hash_mix(&mut root_hash, &(win.hwnd.0 as usize).to_le_bytes());
                cursor.frontier.clear();
                cursor.frontier.push_back((root.clone(), 0, root_hash));
                cursor.has_started = true;
                cursor.sweep_complete = false;
            }

            if let (Ok(true_cond), Ok(cache_req)) =
                (uia.CreateTrueCondition(), uia.CreateCacheRequest())
            {
                let _ = cache_req.AddProperty(UIA_NamePropertyId);
                let _ = cache_req.AddProperty(UIA_BoundingRectanglePropertyId);
                let _ = cache_req.AddProperty(UIA_IsOffscreenPropertyId);
                let _ = cache_req.AddProperty(UIA_ControlTypePropertyId);

                let top_chrome_y = win.win_rect.top + 38;
                let left_rail_x = win.win_rect.left + 64;
                let max_containers = if win.is_foreground {
                    MAX_CONTAINERS_PER_TICK_FG
                } else {
                    MAX_CONTAINERS_PER_TICK_BG
                };
                let mut expanded = 0usize;
                let mut main_batch: Vec<PageElement> = Vec::new();
                let mut chrome_batch: Vec<PageElement> = Vec::new();

                while let Some((node, depth, path_hash)) = cursor.frontier.pop_front() {
                    // Always allow at least 1 container per tick to make forward progress even if
                    // an earlier window or slow COM call consumed part of the budget.
                    if expanded > 0
                        && (expanded >= max_containers
                            || t0.elapsed().as_millis() >= win_budget_ms)
                    {
                        cursor.frontier.push_front((node, depth, path_hash));
                        break;
                    }
                    expanded += 1;

                    let Ok(arr) = node.FindAllBuildCache(TreeScope_Children, &true_cond, &cache_req)
                    else {
                        continue;
                    };
                    let len = arr.Length().unwrap_or(0).max(0) as usize;
                    // UIA `FindAllBuildCache(TreeScope_Children, &true_cond)` returns all logical
                    // children of a scrollable list (e.g. WeChat chat history ordered oldest ->
                    // newest), including offscreen scrolled-out items. Skip offscreen / out-of-view
                    // children BEFORE counting toward `VISIBLE_CHILD_CAP` so visible items at ANY
                    // scroll position (top, middle, or bottom) are never crowded out by offscreen
                    // siblings, while keeping pathological huge lists bounded by `MAX_SCAN_CHILDREN`.
                    const VISIBLE_CHILD_CAP: usize = 256;
                    const MAX_SCAN_CHILDREN: usize = 2048;
                    const HEAD_SCAN_CAP: usize = 256;
                    let child_indices: Vec<usize> = if len <= MAX_SCAN_CHILDREN {
                        (0..len).collect()
                    } else {
                        let tail_start = len - (MAX_SCAN_CHILDREN - HEAD_SCAN_CAP);
                        (0..HEAD_SCAN_CAP).chain(tail_start..len).collect()
                    };

                    let mut processed_visible = 0usize;
                    for i in child_indices {
                        if processed_visible >= VISIBLE_CHILD_CAP {
                            break;
                        }
                        let Ok(child) = arr.GetElement(i as i32) else {
                            continue;
                        };
                        let is_offscreen = child
                            .CachedIsOffscreen()
                            .map(|b| b.as_bool())
                            .unwrap_or(false);

                        let rc_opt = child.CachedBoundingRectangle().ok();
                        let vis_ok = !is_offscreen
                            && rc_opt
                                .map(|rc| {
                                    is_element_visible_in_window(
                                        rc,
                                        win.win_rect,
                                        &win.visible_rects,
                                    )
                                })
                                .unwrap_or(true);

                        let ct = child
                            .CachedControlType()
                            .map(|c| c.0)
                            .unwrap_or(0);

                        // Non-leaf containers whose bounding rect intersects the window (or 0x0
                        // logical Qt/Electron wrappers) may still hold visible descendants even
                        // when the wrapper itself reports `IsOffscreen=true`.
                        // However, offscreen `0x0` virtualized list/tree/data rows (e.g. scrolled-out
                        // WeChat 4.x Qt6 `ListItem`s) must NOT be treated as visible containers,
                        // otherwise 256 offscreen rows exhaust `VISIBLE_CHILD_CAP` and truncate
                        // the visible chat messages at the bottom of the list!
                        let is_virtualized_item = ct == UIA_ListItemControlTypeId.0
                            || ct == UIA_TreeItemControlTypeId.0
                            || ct == UIA_DataItemControlTypeId.0;
                        let may_have_visible_descendants = depth + 1 < MAX_BFS_DEPTH
                            && ct != UIA_TextControlTypeId.0
                            && rc_opt
                                .map(|rc| {
                                    let w = rc.right - rc.left;
                                    let h = rc.bottom - rc.top;
                                    let zero_wrapper =
                                        w <= 0 && h <= 0 && !(is_offscreen && is_virtualized_item);
                                    zero_wrapper
                                        || (rc.right > win.win_rect.left
                                            && rc.left < win.win_rect.right
                                            && rc.bottom > win.win_rect.top
                                            && rc.top < win.win_rect.bottom)
                                })
                                .unwrap_or(true);

                        if !vis_ok && !may_have_visible_descendants {
                            continue;
                        }
                        processed_visible += 1;

                        let mut elem_id = path_hash;
                        hash_mix(&mut elem_id, &(i as u32).to_le_bytes());
                        hash_mix(&mut elem_id, &ct.to_le_bytes());

                        if vis_ok {
                            if let Ok(name_bstr) = child.CachedName() {
                                let s = name_bstr.to_string();
                                let trimmed = s.trim();
                                let char_cnt = trimmed.chars().count();
                                if char_cnt >= 2 {
                                    let text_val: String = if char_cnt > MAX_ELEMENT_CHARS {
                                        trimmed.chars().take(MAX_ELEMENT_CHARS).collect()
                                    } else {
                                        trimmed.to_string()
                                    };
                                    let mut fp = elem_id;
                                    hash_mix(&mut fp, text_val.as_bytes());
                                    if cursor.seen_keys.insert(fp) {
                                        new_count += 1;
                                        // Only classify narrow top titlebar/tab strip or left rail
                                        // non-text controls as chrome, preserving chat headers
                                        // (e.g. WeChat partner nicknames) as first-class hotwords.
                                        let is_chrome = ct != UIA_TextControlTypeId.0
                                            && rc_opt
                                                .map(|rc| {
                                                    rc.bottom <= top_chrome_y
                                                        || rc.right <= left_rail_x
                                                })
                                                .unwrap_or(false);
                                        let pe = PageElement {
                                            id: elem_id,
                                            text: text_val,
                                            is_chrome,
                                        };
                                        if is_chrome {
                                            chrome_batch.push(pe);
                                        } else {
                                            main_batch.push(pe);
                                        }
                                    } else {
                                        skipped_count += 1;
                                    }
                                }
                            }
                        }

                        if may_have_visible_descendants && cursor.frontier.len() < MAX_FRONTIER_SIZE
                        {
                            cursor.frontier.push_back((child, depth + 1, elem_id));
                        }
                    }
                }

                if cursor.frontier.is_empty() {
                    cursor.sweep_complete = true;
                }

                // Emit newest/bottom main-pane elements first (matches chat/editor recency), then chrome
                for pe in main_batch.into_iter().rev() {
                    out_elements.push(pe);
                }
                for pe in chrome_batch {
                    out_elements.push(pe);
                }
            }
        }

        // 2. Focused-element left context + native non-browser `IUIAutomationTextPattern` capture.
        //    Strictly avoided on Chromium/Electron/Firefox windows to prevent browser UI-thread stalls.
        let is_browser = is_chromium_or_browser_class(&win.class_name);
        let is_office_doc_win = win.class_name == "OpusApp" || win.class_name == "WordPadClass";
        let allow_focused_doc_scan = win.is_foreground && !is_browser;
        let need_doc_fallback = !is_browser
            && ((new_count + skipped_count) < 3 || is_office_doc_win || allow_focused_doc_scan);
        let need_uia_left = win.is_foreground && !has_left_ctx;

        let mut best_doc: Option<IUIAutomationElement> = None;
        if need_uia_left || (win.is_foreground && need_doc_fallback) {
            if let Ok(focused) = uia.GetFocusedElement() {
                if !is_password_element(&focused) {
                    if need_uia_left {
                        uia_left = extract_focused_left(&focused);
                    }
                    if need_doc_fallback {
                        if let Ok(walker) = uia.ControlViewWalker() {
                            let mut cur = focused;
                            for _ in 0..12 {
                                if let Ok(ct) = cur.CurrentControlType() {
                                    if ct == UIA_DocumentControlTypeId {
                                        best_doc = Some(cur.clone());
                                        break;
                                    }
                                }
                                if let Ok(parent) = walker.GetParentElement(&cur) {
                                    cur = parent;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if need_doc_fallback && t0.elapsed().as_millis() < win_budget_ms {
            if best_doc.is_none() && ((new_count + skipped_count) < 3 || is_office_doc_win) {
                if let Some(ref wr) = win_root {
                    if let Ok(doc_cond) = uia.CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_DocumentControlTypeId.0 as i32),
                    ) {
                        if let Ok(doc) = wr.FindFirst(TreeScope_Descendants, &doc_cond) {
                            best_doc = Some(doc);
                        }
                    }
                }
            }
            if let Some(ref doc) = best_doc {
                if let Some(doc_txt) =
                    read_visible_document_text(doc, win.win_rect, &win.visible_rects)
                {
                    let mut doc_fp = 0xcbf29ce484222325u64;
                    hash_mix(&mut doc_fp, b"doc:");
                    hash_mix(&mut doc_fp, &(win.hwnd.0 as usize).to_le_bytes());
                    hash_mix(&mut doc_fp, doc_txt.as_bytes());
                    if cursor.seen_keys.insert(doc_fp) {
                        doc_chars = doc_txt.chars().count();
                        extract_short_hotwords_from_text(&doc_txt, hw_seen, extra_hotwords, true);
                        let capped: String = doc_txt.chars().take(MAX_CHARS / 2).collect();
                        out_elements.push(PageElement {
                            id: doc_fp,
                            text: capped,
                            is_chrome: false,
                        });
                    }
                }
            }
        }
    }

    CaptureResult {
        uia_left,
        new_count,
        skipped_count,
        doc_chars,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn test_subtract_occluders_full_cover_and_split_screen() {
        let bg = mk_rect(0, 0, 1920, 1080);
        // Maximized foreground window completely covers background window
        let fg_max = mk_rect(0, 0, 1920, 1080);
        assert!(subtract_occluders(bg, &[fg_max]).is_empty());

        // Split-screen: left window [0..960], right window [960..1920] -> zero overlap!
        let left_win = mk_rect(0, 0, 960, 1080);
        let right_win = mk_rect(960, 0, 1920, 1080);
        let vis_right = subtract_occluders(right_win, &[left_win]);
        assert_eq!(vis_right.len(), 1);
        assert_eq!(rect_area(vis_right[0]), rect_area(right_win));

        // Partial overlap: foreground covers left half of background window
        let vis_partial = subtract_occluders(bg, &[left_win]);
        let uncovered: i64 = vis_partial.iter().map(|&r| rect_area(r)).sum();
        assert_eq!(uncovered, 960 * 1080);
    }

    #[test]
    fn test_element_visibility_rejects_out_of_window_and_occluded() {
        let win_rect = mk_rect(100, 100, 900, 700);
        // Another window in front covers [100..450, 100..700]
        let front_win = mk_rect(0, 0, 450, 800);
        let visible_rects = subtract_occluders(win_rect, &[front_win]);

        // 1. Inside uncovered portion of window -> VISIBLE
        assert!(is_element_visible_in_window(
            mk_rect(500, 200, 750, 240),
            win_rect,
            &visible_rects
        ));

        // 2. Scrolled above window top (outside window bounds) -> REJECTED
        assert!(!is_element_visible_in_window(
            mk_rect(500, 20, 750, 80),
            win_rect,
            &visible_rects
        ));

        // 3. Scrolled below window bottom -> REJECTED
        assert!(!is_element_visible_in_window(
            mk_rect(500, 720, 750, 760),
            win_rect,
            &visible_rects
        ));

        // 4. Mostly outside window (only 10% sliver peeking in) -> REJECTED
        assert!(!is_element_visible_in_window(
            mk_rect(500, 696, 600, 736),
            win_rect,
            &visible_rects
        ));

        // 5. Inside window bounds, but occluded by front_win -> REJECTED
        assert!(!is_element_visible_in_window(
            mk_rect(150, 200, 400, 240),
            win_rect,
            &visible_rects
        ));

        // 6. Collapsed / zero-area element -> REJECTED
        assert!(!is_element_visible_in_window(
            mk_rect(500, 200, 500, 200),
            win_rect,
            &visible_rects
        ));
    }
}
