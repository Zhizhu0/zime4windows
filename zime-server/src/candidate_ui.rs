use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
    KillTimer, LoadCursorW, RegisterClassExW, SendMessageTimeoutW, SetTimer, SetWindowLongPtrW,
    ShowWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MA_NOACTIVATE, SMTO_ABORTIFHUNG,
    SMTO_NORMAL, SW_HIDE, WM_COPYDATA, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_NCHITTEST, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use zime_runtime::skin::{SkinManager, SkinPackage, SkinSettings};
use zime_runtime::{PunctuationMode, ScriptMode};

use crate::d2d_render::D2dRenderer;
use crate::protocol::CandidateViewState;
use crate::session::SharedEngine;
use crate::skin_media::MediaCache;
use crate::skin_render::{draw_surface, measure_surface, HitKind, HitRegion, RenderState};

const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const ANIM_TIMER_ID: usize = 1;
const ZIME_OVERLAY_MAGIC: usize = 0x5A49_4D45; // "ZIME"
const ZBID_DESKTOP: u32 = 1;

#[repr(C)]
struct ZimeOverlayHeader {
    visible: u32,
    win_x: i32,
    win_y: i32,
    px_w: u32,
    px_h: u32,
}

fn query_window_band(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return ZBID_DESKTOP;
    }
    type GetWindowBandFn = unsafe extern "system" fn(HWND, *mut u32) -> i32;
    unsafe {
        let Ok(huser) = GetModuleHandleW(w!("user32.dll")) else {
            return ZBID_DESKTOP;
        };
        let Some(proc) = GetProcAddress(huser, windows::core::s!("GetWindowBand")) else {
            return ZBID_DESKTOP;
        };
        let f: GetWindowBandFn = std::mem::transmute(proc);
        let mut band = ZBID_DESKTOP;
        if f(hwnd, &mut band) != 0 {
            band
        } else {
            ZBID_DESKTOP
        }
    }
}

fn send_tsf_overlay(
    target_hwnd: u64,
    visible: bool,
    win_x: i32,
    win_y: i32,
    px_w: u32,
    px_h: u32,
    pixels: &[u8],
) -> bool {
    if target_hwnd == 0 {
        return false;
    }
    let hdr = ZimeOverlayHeader {
        visible: if visible { 1 } else { 0 },
        win_x,
        win_y,
        px_w,
        px_h,
    };
    let hdr_bytes = unsafe {
        std::slice::from_raw_parts(
            (&hdr as *const ZimeOverlayHeader) as *const u8,
            std::mem::size_of::<ZimeOverlayHeader>(),
        )
    };
    let mut payload = Vec::with_capacity(hdr_bytes.len() + pixels.len());
    payload.extend_from_slice(hdr_bytes);
    payload.extend_from_slice(pixels);

    let cds = COPYDATASTRUCT {
        dwData: ZIME_OVERLAY_MAGIC,
        cbData: payload.len() as u32,
        lpData: payload.as_mut_ptr() as *mut core::ffi::c_void,
    };
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND(target_hwnd as *mut core::ffi::c_void),
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            80,
            Some(&mut result),
        )
    };
    ok.0 != 0 && result != 0
}

fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn system_is_dark_mode() -> bool {
    unsafe {
        let mut val: u32 = 1;
        let mut size: u32 = 4;
        let subkey = wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let name = wide_null("AppsUseLightTheme");
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        status.is_ok() && val == 0
    }
}

pub fn resolve_is_dark(theme_mode: &str) -> bool {
    match theme_mode {
        "dark" => true,
        "light" => false,
        _ => system_is_dark_mode(),
    }
}

struct CandidateInner {
    engine: SharedEngine,
    state: CandidateViewState,
    skin: SkinPackage,
    skin_dir: Option<PathBuf>,
    skin_settings: SkinSettings,
    punct: PunctuationMode,
    script: ScriptMode,
    today_chars: u64,
    wpm: u32,
    hits: Vec<HitRegion>,
    hover_cand: Option<usize>,
    hover_action: Option<String>,
    dpi_scale: f32,
    anim_start: Instant,
    timer_active: bool,
    last_overlay_hwnd: u64,
    renderer: D2dRenderer,
    cache: MediaCache,
}

pub struct CandidateWindow {
    hwnd: HWND,
    inner: Box<Mutex<CandidateInner>>,
}

impl CandidateWindow {
    pub fn new(engine: SharedEngine) -> Result<Box<Self>, String> {
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class_name = w!("ZimeCandidateWindowClass");

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(cand_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let renderer = D2dRenderer::new()?;
            let (skin, skin_dir, skin_settings, punct, script, today_chars, wpm) = engine
                .lock()
                .map(|m| m.skin_snapshot())
                .unwrap_or_else(|_| {
                    (
                        SkinManager::builtin_default_skin(),
                        None,
                        SkinSettings::default(),
                        PunctuationMode::Chinese,
                        ScriptMode::Simplified,
                        0,
                        0,
                    )
                });

            let inner = Box::new(Mutex::new(CandidateInner {
                engine,
                state: CandidateViewState::default(),
                skin,
                skin_dir,
                skin_settings,
                punct,
                script,
                today_chars,
                wpm,
                hits: Vec::new(),
                hover_cand: None,
                hover_action: None,
                dpi_scale: 1.0,
                anim_start: Instant::now(),
                timer_active: false,
                last_overlay_hwnd: 0,
                renderer,
                cache: MediaCache::new(),
            }));

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!("ZIME Candidate"),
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
            .map_err(|e| format!("CreateWindowExW candidate failed: {}", e))?;

            let ptr = (&*inner as *const Mutex<CandidateInner>) as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);

            Ok(Box::new(Self { hwnd, inner }))
        }
    }

    pub fn update(&self, state: CandidateViewState) {
        if let Ok(mut g) = self.inner.lock() {
            g.state = state;
            g.hover_cand = None;
            g.hover_action = None;
        }
        render_candidate_window(self.hwnd, &self.inner);
    }

    pub fn sync_skin(&self) {
        let snap = self.inner.lock().ok().and_then(|g| g.engine.lock().ok().map(|m| m.skin_snapshot()));
        if let (Some((skin, skin_dir, ss, punct, script, today, wpm)), Ok(mut g)) = (snap, self.inner.lock()) {
            g.skin = skin;
            g.skin_dir = skin_dir;
            g.skin_settings = ss;
            g.punct = punct;
            g.script = script;
            g.today_chars = today;
            g.wpm = wpm;
            g.cache.clear();
        }
        render_candidate_window(self.hwnd, &self.inner);
    }
}

fn update_anim_timer(hwnd: HWND, g: &mut CandidateInner, need_anim: bool) {
    unsafe {
        if need_anim && !g.timer_active {
            let fps = g.skin_settings.max_animation_fps.clamp(1, 60);
            let interval_ms = (1000 / fps).max(16);
            SetTimer(Some(hwnd), ANIM_TIMER_ID, interval_ms, None);
            g.timer_active = true;
        } else if !need_anim && g.timer_active {
            let _ = KillTimer(Some(hwnd), ANIM_TIMER_ID);
            g.timer_active = false;
        }
    }
}

fn render_candidate_window(hwnd: HWND, inner_mutex: &Mutex<CandidateInner>) {
    let Ok(mut g) = inner_mutex.lock() else {
        return;
    };
    if !g.state.visible || g.state.raw_display.is_empty() || !g.skin.surfaces.candidate.enabled {
        update_anim_timer(hwnd, &mut g, false);
        if g.last_overlay_hwnd != 0 {
            let prev = g.last_overlay_hwnd;
            g.last_overlay_hwnd = 0;
            let _ = send_tsf_overlay(prev, false, 0, 0, 0, 0, &[]);
        }
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }

    let need_anim = g.skin.has_live_animation();
    update_anim_timer(hwnd, &mut g, need_anim);

    let dark = resolve_is_dark(&g.skin_settings.theme_mode);
    let mut caret_pt = POINT {
        x: g.state.caret[0],
        y: g.state.caret[1],
    };
    let mut effective_caret = g.state.caret;
    if effective_caret[0] == 0 && effective_caret[1] == 0 {
        let mut cur = POINT::default();
        if unsafe { GetCursorPos(&mut cur).is_ok() } {
            caret_pt = cur;
            effective_caret = [cur.x, cur.y, 0, 18];
        }
    }

    let (work_rect, dpi_scale) = unsafe {
        let hmon = MonitorFromPoint(caret_pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let mut dx = 96u32;
        let mut dy = 96u32;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() {
            (dx as f32 / 96.0).clamp(1.0, 3.0)
        } else {
            1.0
        };
        (mi.rcWork, scale)
    };
    g.dpi_scale = dpi_scale;

    let time_ms = g.anim_start.elapsed().as_millis() as u64;
    let caret_off = g.skin.surfaces.candidate.caret_offset.unwrap_or([0.0, 6.0]);

    let fg_band = unsafe { query_window_band(GetForegroundWindow()) };
    let active_tsf_hwnd = g
        .engine
        .lock()
        .map(|m| m.active_tsf_hwnd())
        .unwrap_or(0);
    let use_tsf_overlay = fg_band > ZBID_DESKTOP && active_tsf_hwnd != 0;
    let prev_overlay_hwnd = g.last_overlay_hwnd;

    let (win_x, win_y, px_w, px_h, new_hits, overlay_used_hwnd) = {
        let InnerParts {
            ref renderer,
            ref mut cache,
            ref skin,
            ref skin_dir,
            ref state,
            ref hover_cand,
            ref hover_action,
            punct,
            script,
            today_chars,
            wpm,
            ..
        } = &mut *g;

        let mut state_adj = state.clone();
        state_adj.caret = effective_caret;
        let rs = RenderState {
            view: &state_adj,
            is_dark: dark,
            time_ms,
            skin_dir: skin_dir.as_deref(),
            hover_cand: *hover_cand,
            hover_action: hover_action.as_deref(),
            punctuation_mode: *punct,
            script_mode: *script,
            today_chars: *today_chars,
            wpm: *wpm,
            kb_layout: None,
            kb_hover_norm: None,
            kb_last_tap_norm: None,
            kb_pressing: false,
        };

        let mut frame = measure_surface(skin, "candidate", &rs, renderer.dwrite(), cache);
        let px_w = (frame.win_w_dip * dpi_scale).ceil().max(1.0) as i32;
        let px_h = (frame.win_h_dip * dpi_scale).ceil().max(1.0) as i32;

        // Anchor the main card (not out-of-bounds stickers) to the caret.
        let mut wx = effective_caret[0] + (caret_off[0] * dpi_scale) as i32
            - (frame.card_origin_x * dpi_scale) as i32;
        let caret_bottom =
            effective_caret[1] + effective_caret[3].max(20) + (caret_off[1] * dpi_scale) as i32;
        let mut wy = caret_bottom - (frame.card_origin_y * dpi_scale) as i32;

        if wx + px_w > work_rect.right {
            wx = (work_rect.right - px_w).max(work_rect.left);
        }
        if wx < work_rect.left {
            wx = work_rect.left;
        }
        if wy + px_h > work_rect.bottom {
            let above = effective_caret[1]
                - ((frame.card_origin_y + frame.card_h) * dpi_scale) as i32
                - (4.0 * dpi_scale) as i32;
            wy = above.max(work_rect.top);
        }
        if wy < work_rect.top {
            wy = work_rect.top;
        }

        let mut used_overlay = 0u64;
        if use_tsf_overlay {
            if let Some(pixels) =
                renderer.render_to_bgra(px_w as u32, px_h as u32, dpi_scale, |dc, dw| {
                    draw_surface(dc, dw, skin, "candidate", &mut frame, &rs, cache);
                })
            {
                let sent = send_tsf_overlay(
                    active_tsf_hwnd,
                    true,
                    wx,
                    wy,
                    px_w as u32,
                    px_h as u32,
                    &pixels,
                );
                if sent {
                    used_overlay = active_tsf_hwnd;
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                } else {
                    zime_runtime::logger::log_line(
                        "UI",
                        &format!(
                            "tsf_overlay send failed band={} hwnd=0x{:X}, falling back to desktop window",
                            fg_band, active_tsf_hwnd
                        ),
                    );
                }
            }
        }
        if used_overlay == 0 {
            renderer.render_to_layered_window(hwnd, wx, wy, px_w, px_h, dpi_scale, |dc, dw| {
                draw_surface(dc, dw, skin, "candidate", &mut frame, &rs, cache);
            });
        }
        (wx, wy, px_w, px_h, frame.hits, used_overlay)
    };
    if prev_overlay_hwnd != 0 && prev_overlay_hwnd != overlay_used_hwnd {
        let _ = send_tsf_overlay(prev_overlay_hwnd, false, 0, 0, 0, 0, &[]);
    }
    g.last_overlay_hwnd = overlay_used_hwnd;
    let _ = (win_x, win_y, px_w, px_h);
    g.hits = new_hits;
}

type InnerParts = CandidateInner;

unsafe extern "system" fn cand_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => return LRESULT(1),
        WM_TIMER => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<CandidateInner>;
            if !ptr.is_null() {
                render_candidate_window(hwnd, &*ptr);
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<CandidateInner>;
            if !ptr.is_null() {
                let mutex = &*ptr;
                let mx = (lparam.0 & 0xFFFF) as i16 as f32;
                let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let mut changed = false;
                if let Ok(mut g) = mutex.lock() {
                    let dx = mx / g.dpi_scale;
                    let dy = my / g.dpi_scale;
                    let mut new_cand = None;
                    let mut new_act = None;
                    for hr in g.hits.iter().rev() {
                        if hr.contains(dx, dy) {
                            match &hr.kind {
                                HitKind::Candidate(i) => {
                                    new_cand = Some(*i);
                                    break;
                                }
                                HitKind::ExpandedCandidate { flat_idx, .. } => {
                                    new_cand = Some(*flat_idx);
                                    break;
                                }
                                HitKind::Action(a) => {
                                    new_act = Some(a.clone());
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    if new_cand != g.hover_cand || new_act != g.hover_action {
                        g.hover_cand = new_cand;
                        g.hover_action = new_act;
                        changed = true;
                    }
                }
                if changed {
                    render_candidate_window(hwnd, mutex);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE_MSG => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<CandidateInner>;
            if !ptr.is_null() {
                let mutex = &*ptr;
                if let Ok(mut g) = mutex.lock() {
                    g.hover_cand = None;
                    g.hover_action = None;
                }
                render_candidate_window(hwnd, mutex);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<CandidateInner>;
            if !ptr.is_null() {
                let mutex = &*ptr;
                let mx = (lparam.0 & 0xFFFF) as i16 as f32;
                let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let action = if let Ok(g) = mutex.lock() {
                    let dx = mx / g.dpi_scale;
                    let dy = my / g.dpi_scale;
                    g.hits
                        .iter()
                        .rev()
                        .find(|r| r.contains(dx, dy))
                        .map(|r| (g.engine.clone(), r.kind.clone()))
                } else {
                    None
                };

                if let Some((eng, kind)) = action {
                    if let Ok(mut mgr) = eng.lock() {
                        match kind {
                            HitKind::Candidate(slot) => mgr.select_page_candidate_external(slot),
                            HitKind::ExpandedCandidate { page, slot, .. } => {
                                mgr.select_candidate_at_page_external(page, slot)
                            }
                            HitKind::AiSuggestion => mgr.commit_ai_suggestion_external(),
                            HitKind::PrevPage => mgr.turn_page_external(-1),
                            HitKind::NextPage => mgr.turn_page_external(1),
                            HitKind::Action(act) => mgr.handle_skin_action(&act),
                            _ => {}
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
