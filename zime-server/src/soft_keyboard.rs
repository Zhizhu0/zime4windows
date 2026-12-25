use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetWindowLongPtrW, LoadCursorW,
    RegisterClassExW, SetWindowLongPtrW, ShowWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA,
    IDC_ARROW, MA_NOACTIVATE, SW_HIDE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use zime_core::KeyboardLayout;
use zime_runtime::skin::{SkinManager, SkinPackage, SkinSettings};
use zime_runtime::{PunctuationMode, ScriptMode};

use crate::candidate_ui::resolve_is_dark;
use crate::d2d_render::D2dRenderer;
use crate::protocol::CandidateViewState;
use crate::session::SharedEngine;
use crate::skin_media::MediaCache;
use crate::skin_render::{draw_surface, measure_surface, HitKind, HitRegion, RenderState};

struct SoftKbInner {
    engine: SharedEngine,
    visible: bool,
    win_x: i32,
    win_y: i32,
    dpi_scale: f32,
    state: CandidateViewState,
    layout: KeyboardLayout,
    skin: SkinPackage,
    skin_dir: Option<PathBuf>,
    skin_settings: SkinSettings,
    punct: PunctuationMode,
    script: ScriptMode,
    today_chars: u64,
    wpm: u32,
    hits: Vec<HitRegion>,
    kb_canvas_rect: Option<D2D_RECT_F>,
    hover_norm: Option<(f64, f64)>,
    last_tap_norm: Option<(f64, f64)>,
    hover_action: Option<String>,
    pressing_canvas: bool,
    dragging: bool,
    drag_start_cursor: POINT,
    drag_start_win: (i32, i32),
    anim_start: Instant,
    renderer: D2dRenderer,
    cache: MediaCache,
}

pub struct SoftKeyboardWindow {
    hwnd: HWND,
    inner: Box<Mutex<SoftKbInner>>,
}

impl SoftKeyboardWindow {
    pub fn new(engine: SharedEngine) -> Result<Box<Self>, String> {
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class_name = w!("ZimeSoftKeyboardWindowClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(softkb_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let renderer = D2dRenderer::new()?;
            let (layout, state, (skin, skin_dir, skin_settings, punct, script, today_chars, wpm)) =
                engine
                    .lock()
                    .map(|m| (m.keyboard_layout(), m.view_state(), m.skin_snapshot()))
                    .unwrap_or_else(|_| {
                        (
                            KeyboardLayout::qwerty_staggered(),
                            CandidateViewState::default(),
                            (
                                SkinManager::builtin_default_skin(),
                                None,
                                SkinSettings::default(),
                                PunctuationMode::Chinese,
                                ScriptMode::Simplified,
                                0,
                                0,
                            ),
                        )
                    });

            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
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

            let init_x = (mi.rcWork.right - (520.0 * scale) as i32).max(mi.rcWork.left);
            let init_y = (mi.rcWork.bottom - (380.0 * scale) as i32).max(mi.rcWork.top);

            let inner = Box::new(Mutex::new(SoftKbInner {
                engine,
                visible: false,
                win_x: init_x,
                win_y: init_y,
                dpi_scale: scale,
                state,
                layout,
                skin,
                skin_dir,
                skin_settings,
                punct,
                script,
                today_chars,
                wpm,
                hits: Vec::new(),
                kb_canvas_rect: None,
                hover_norm: None,
                last_tap_norm: None,
                hover_action: None,
                pressing_canvas: false,
                dragging: false,
                drag_start_cursor: POINT::default(),
                drag_start_win: (init_x, init_y),
                anim_start: Instant::now(),
                renderer,
                cache: MediaCache::new(),
            }));

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!("ZIME 软键盘"),
                WS_POPUP,
                init_x,
                init_y,
                1,
                1,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("CreateWindowExW softkb failed: {}", e))?;

            let ptr = (&*inner as *const Mutex<SoftKbInner>) as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);

            Ok(Box::new(Self { hwnd, inner }))
        }
    }

    pub fn toggle(&self) {
        let now_visible = if let Ok(mut g) = self.inner.lock() {
            g.visible = !g.visible;
            g.visible
        } else {
            return;
        };
        if now_visible {
            self.sync_from_engine();
            render_soft_keyboard(self.hwnd, &self.inner);
        } else {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn update_state(&self, state: CandidateViewState) {
        let should_render = if let Ok(mut g) = self.inner.lock() {
            g.state = state;
            g.visible
        } else {
            false
        };
        if should_render {
            render_soft_keyboard(self.hwnd, &self.inner);
        }
    }

    pub fn sync_from_engine(&self) {
        let snap = self.inner.lock().ok().and_then(|g| {
            g.engine
                .lock()
                .ok()
                .map(|m| (m.keyboard_layout(), m.view_state(), m.skin_snapshot()))
        });
        let should_render = if let (Some((layout, state, (skin, skin_dir, ss, punct, script, today, wpm))), Ok(mut g)) =
            (snap, self.inner.lock())
        {
            g.layout = layout;
            g.state = state;
            g.skin = skin;
            g.skin_dir = skin_dir;
            g.skin_settings = ss;
            g.punct = punct;
            g.script = script;
            g.today_chars = today;
            g.wpm = wpm;
            g.cache.clear();
            g.visible
        } else {
            false
        };
        if should_render {
            render_soft_keyboard(self.hwnd, &self.inner);
        }
    }
}

fn render_soft_keyboard(hwnd: HWND, inner_mutex: &Mutex<SoftKbInner>) {
    let Ok(mut g) = inner_mutex.lock() else {
        return;
    };
    if !g.visible || !g.skin.surfaces.soft_keyboard.enabled {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }

    let dark = resolve_is_dark(&g.skin_settings.theme_mode);
    let dpi_scale = unsafe {
        let hmon = MonitorFromPoint(POINT { x: g.win_x, y: g.win_y }, MONITOR_DEFAULTTONEAREST);
        let mut dx = 96u32;
        let mut dy = 96u32;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() {
            (dx as f32 / 96.0).clamp(1.0, 3.0)
        } else {
            1.0
        }
    };
    g.dpi_scale = dpi_scale;
    let time_ms = g.anim_start.elapsed().as_millis() as u64;
    let win_x = g.win_x;
    let win_y = g.win_y;

    let (hits, kb_rect) = {
        let SoftKbInner {
            ref renderer,
            ref mut cache,
            ref skin,
            ref skin_dir,
            ref state,
            ref layout,
            ref hover_action,
            ref hover_norm,
            ref last_tap_norm,
            pressing_canvas,
            punct,
            script,
            today_chars,
            wpm,
            ..
        } = &mut *g;

        let rs = RenderState {
            view: state,
            is_dark: dark,
            time_ms,
            skin_dir: skin_dir.as_deref(),
            hover_cand: None,
            hover_action: hover_action.as_deref(),
            punctuation_mode: *punct,
            script_mode: *script,
            today_chars: *today_chars,
            wpm: *wpm,
            kb_layout: Some(layout),
            kb_hover_norm: *hover_norm,
            kb_last_tap_norm: *last_tap_norm,
            kb_pressing: *pressing_canvas,
        };
        let mut frame = measure_surface(skin, "soft_keyboard", &rs, renderer.dwrite(), cache);
        let px_w = (frame.win_w_dip * dpi_scale).ceil().max(1.0) as i32;
        let px_h = (frame.win_h_dip * dpi_scale).ceil().max(1.0) as i32;
        renderer.render_to_layered_window(hwnd, win_x, win_y, px_w, px_h, dpi_scale, |dc, dw| {
            draw_surface(dc, dw, skin, "soft_keyboard", &mut frame, &rs, cache);
        });
        (frame.hits, frame.kb_canvas_rect)
    };
    g.hits = hits;
    g.kb_canvas_rect = kb_rect;
}

unsafe extern "system" fn softkb_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<SoftKbInner>;
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => return LRESULT(1),
        WM_MOUSEMOVE if !ptr.is_null() => {
            let mutex = &*ptr;
            let mut need_render = false;
            if let Ok(mut g) = mutex.lock() {
                if g.dragging {
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    g.win_x = g.drag_start_win.0 + (cur.x - g.drag_start_cursor.x);
                    g.win_y = g.drag_start_win.1 + (cur.y - g.drag_start_cursor.y);
                    need_render = true;
                } else {
                    let mx = (lparam.0 & 0xFFFF) as i16 as f32 / g.dpi_scale;
                    let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / g.dpi_scale;
                    let new_norm = g.kb_canvas_rect.and_then(|r| {
                        if mx >= r.left && mx <= r.right && my >= r.top && my <= r.bottom {
                            Some((
                                ((mx - r.left) / (r.right - r.left).max(1.0)) as f64,
                                ((my - r.top) / (r.bottom - r.top).max(1.0)) as f64,
                            ))
                        } else {
                            None
                        }
                    });
                    let new_act = g.hits.iter().rev().find_map(|h| {
                        if h.contains(mx, my) {
                            if let HitKind::Action(a) = &h.kind {
                                return Some(a.clone());
                            }
                        }
                        None
                    });
                    if new_norm != g.hover_norm || new_act != g.hover_action {
                        g.hover_norm = new_norm;
                        g.hover_action = new_act;
                        need_render = true;
                    }
                }
            }
            if need_render {
                render_soft_keyboard(hwnd, mutex);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN if !ptr.is_null() => {
            let mutex = &*ptr;
            let mut action: Option<(SharedEngine, HitKind, Option<(f64, f64)>)> = None;
            if let Ok(mut g) = mutex.lock() {
                let mx = (lparam.0 & 0xFFFF) as i16 as f32 / g.dpi_scale;
                let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / g.dpi_scale;
                if let Some(hr) = g.hits.iter().rev().find(|h| h.contains(mx, my)).cloned() {
                    match hr.kind {
                        HitKind::DragWindow => {
                            let mut cur = POINT::default();
                            let _ = GetCursorPos(&mut cur);
                            g.dragging = true;
                            g.drag_start_cursor = cur;
                            g.drag_start_win = (g.win_x, g.win_y);
                            let _ = SetCapture(hwnd);
                        }
                        HitKind::KbCanvas => {
                            if let Some(r) = g.kb_canvas_rect {
                                let nx = ((mx - r.left) / (r.right - r.left).max(1.0)).clamp(0.0, 1.0) as f64;
                                let ny = ((my - r.top) / (r.bottom - r.top).max(1.0)).clamp(0.0, 1.0) as f64;
                                g.pressing_canvas = true;
                                g.last_tap_norm = Some((nx, ny));
                                action = Some((g.engine.clone(), HitKind::KbCanvas, Some((nx, ny))));
                            }
                        }
                        other => {
                            action = Some((g.engine.clone(), other, None));
                        }
                    }
                }
            }
            if let Some((eng, kind, norm)) = action {
                if let Ok(mut mgr) = eng.lock() {
                    match kind {
                        HitKind::KbCanvas => {
                            if let Some((nx, ny)) = norm {
                                mgr.push_soft_touch(nx, ny);
                            }
                        }
                        HitKind::Candidate(i) => mgr.select_page_candidate_external(i),
                        HitKind::PrevPage => mgr.turn_page_external(-1),
                        HitKind::NextPage => mgr.turn_page_external(1),
                        HitKind::Action(a) => mgr.handle_skin_action(&a),
                        _ => {}
                    }
                }
            }
            render_soft_keyboard(hwnd, mutex);
            return LRESULT(0);
        }
        WM_LBUTTONUP if !ptr.is_null() => {
            let mutex = &*ptr;
            if let Ok(mut g) = mutex.lock() {
                if g.dragging {
                    g.dragging = false;
                    let _ = ReleaseCapture();
                }
                g.pressing_canvas = false;
            }
            render_soft_keyboard(hwnd, mutex);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
