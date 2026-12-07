use std::collections::HashMap;
use std::sync::Mutex;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, D2D1_ELLIPSE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR,
    DWRITE_FONT_WEIGHT_SEMI_BOLD,
};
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
use windows_numerics::Vector2;
use zime_core::KeyboardLayout;

const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

use crate::candidate_ui::system_is_dark_mode;
use crate::d2d_render::{draw_text_in_rect, rgba, D2dRenderer};
use crate::protocol::CandidateViewState;
use crate::session::SharedEngine;

const SHADOW_PAD: f32 = 16.0;
const CARD_W: f32 = 468.0;
const CARD_H: f32 = 316.0;

#[derive(Clone, Copy)]
struct RectF {
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

impl RectF {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.l && x <= self.r && y >= self.t && y <= self.b
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.l,
            top: self.t,
            right: self.r,
            bottom: self.b,
        }
    }
    fn w(&self) -> f32 {
        self.r - self.l
    }
    fn h(&self) -> f32 {
        self.b - self.t
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionBtn {
    Clear,
    Space,
    Backspace,
    Enter,
    ToggleLayout,
    Close,
    PrevPage,
    NextPage,
}

struct SoftKbInner {
    engine: SharedEngine,
    visible: bool,
    win_x: i32,
    win_y: i32,
    dpi_scale: f32,
    state: CandidateViewState,
    layout: KeyboardLayout,
    number_hints: HashMap<char, char>,
    symbol_hints: HashMap<char, String>,
    /// Key canvas rect in DIPs (maps 1:1 to normalized [0.0, 1.0] x [0.0, 1.0])
    canvas_rect: RectF,
    header_rect: RectF,
    cand_rects: Vec<RectF>,
    btn_rects: Vec<(ActionBtn, RectF)>,
    /// Live hover / touch coordinate in normalized [0, 1] x [0, 1]
    hover_norm: Option<(f64, f64)>,
    last_tap_norm: Option<(f64, f64)>,
    pressing_canvas: bool,
    dragging: bool,
    drag_start_cursor: POINT,
    drag_start_win: (i32, i32),
    hover_cand: Option<usize>,
    hover_btn: Option<ActionBtn>,
    renderer: D2dRenderer,
    fmt_title: IDWriteTextFormat,
    fmt_small: IDWriteTextFormat,
    fmt_cand: IDWriteTextFormat,
    fmt_key: IDWriteTextFormat,
    fmt_sub: IDWriteTextFormat,
    fmt_action: IDWriteTextFormat,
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

            let (init_layout, init_state, num_hints, sym_hints) = {
                let mgr = engine.lock().map_err(|_| "lock failed")?;
                let cfg = mgr.config();
                let mut sh = HashMap::new();
                for (k, v) in &cfg.symbol_map {
                    if let (Some(ch), Some(first)) = (k.chars().next(), v.first()) {
                        if k.chars().count() == 1 {
                            let label = if v.len() > 1 {
                                format!("{}…", first)
                            } else {
                                first.clone()
                            };
                            sh.insert(ch.to_ascii_lowercase(), label);
                        }
                    }
                }
                (
                    mgr.keyboard_layout(),
                    mgr.view_state(),
                    cfg.number_map.clone(),
                    sh,
                )
            };

            // Default bottom-right position on primary monitor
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

            let win_w = ((CARD_W + SHADOW_PAD * 2.0) * scale).ceil() as i32;
            let win_h = ((CARD_H + SHADOW_PAD * 2.0) * scale).ceil() as i32;
            let init_x = (mi.rcWork.right - win_w - (24.0 * scale) as i32).max(mi.rcWork.left);
            let init_y = (mi.rcWork.bottom - win_h - (24.0 * scale) as i32).max(mi.rcWork.top);

            let header_rect = RectF {
                l: SHADOW_PAD,
                t: SHADOW_PAD,
                r: SHADOW_PAD + CARD_W,
                b: SHADOW_PAD + 36.0,
            };
            let canvas_rect = RectF {
                l: SHADOW_PAD + 10.0,
                t: SHADOW_PAD + 84.0,
                r: SHADOW_PAD + CARD_W - 10.0,
                b: SHADOW_PAD + 258.0,
            };

            let fmt_title = renderer.create_text_format(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, false)?;
            let fmt_small = renderer.create_text_format(11.0, DWRITE_FONT_WEIGHT_REGULAR, true)?;
            let fmt_cand = renderer.create_text_format(15.0, DWRITE_FONT_WEIGHT_MEDIUM, true)?;
            let fmt_key = renderer.create_text_format(17.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, true)?;
            let fmt_sub = renderer.create_text_format(9.5, DWRITE_FONT_WEIGHT_REGULAR, true)?;
            let fmt_action = renderer.create_text_format(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, true)?;

            let inner = Box::new(Mutex::new(SoftKbInner {
                engine,
                visible: false,
                win_x: init_x,
                win_y: init_y,
                dpi_scale: scale,
                state: init_state,
                layout: init_layout,
                number_hints: num_hints,
                symbol_hints: sym_hints,
                canvas_rect,
                header_rect,
                cand_rects: Vec::new(),
                btn_rects: Vec::new(),
                hover_norm: None,
                last_tap_norm: None,
                pressing_canvas: false,
                dragging: false,
                drag_start_cursor: POINT::default(),
                drag_start_win: (init_x, init_y),
                hover_cand: None,
                hover_btn: None,
                renderer,
                fmt_title,
                fmt_small,
                fmt_cand,
                fmt_key,
                fmt_sub,
                fmt_action,
            }));

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!("ZIME 软键盘"),
                WS_POPUP,
                init_x,
                init_y,
                win_w,
                win_h,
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
            // Switch to downloaded mobile layout if available and no layout is configured yet
            let eng = self.inner.lock().ok().map(|g| g.engine.clone());
            if let Some(eng) = eng {
                if let Ok(mut mgr) = eng.lock() {
                    if mgr.keyboard_layout().keys.is_empty() {
                        let _ = mgr.set_layout_by_name("mobile");
                    }
                }
            }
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
        let eng = self.inner.lock().ok().map(|g| g.engine.clone());
        let snapshot = eng.and_then(|e| {
            e.lock().ok().map(|mgr| {
                let cfg = mgr.config();
                let mut sh = HashMap::new();
                for (k, v) in &cfg.symbol_map {
                    if let (Some(ch), Some(first)) = (k.chars().next(), v.first()) {
                        if k.chars().count() == 1 {
                            let label = if v.len() > 1 {
                                format!("{}…", first)
                            } else {
                                first.clone()
                            };
                            sh.insert(ch.to_ascii_lowercase(), label);
                        }
                    }
                }
                (
                    mgr.keyboard_layout(),
                    mgr.view_state(),
                    cfg.number_map.clone(),
                    sh,
                )
            })
        });
        let should_render = if let (Some((layout, state, num_h, sym_h)), Ok(mut g)) =
            (snapshot, self.inner.lock())
        {
            g.layout = layout;
            g.state = state;
            g.number_hints = num_h;
            g.symbol_hints = sym_h;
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
    if !g.visible {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }

    let dark = system_is_dark_mode();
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

    let win_w_dip = CARD_W + SHADOW_PAD * 2.0;
    let win_h_dip = CARD_H + SHADOW_PAD * 2.0;
    let px_w = (win_w_dip * dpi_scale).ceil() as i32;
    let px_h = (win_h_dip * dpi_scale).ceil() as i32;

    // Pre-compute interactive button and candidate hit rects before drawing.
    let hdr_y = SHADOW_PAD + 7.0;
    let layout_btn = RectF {
        l: SHADOW_PAD + CARD_W - 118.0,
        t: hdr_y + 4.0,
        r: SHADOW_PAD + CARD_W - 44.0,
        b: hdr_y + 26.0,
    };
    let close_btn = RectF {
        l: SHADOW_PAD + CARD_W - 36.0,
        t: hdr_y + 4.0,
        r: SHADOW_PAD + CARD_W - 12.0,
        b: hdr_y + 26.0,
    };
    let strip_rect = RectF {
        l: SHADOW_PAD + 10.0,
        t: SHADOW_PAD + 38.0,
        r: SHADOW_PAD + CARD_W - 10.0,
        b: SHADOW_PAD + 78.0,
    };
    let prev_r = RectF {
        l: strip_rect.r - 44.0,
        t: strip_rect.t + 7.0,
        r: strip_rect.r - 24.0,
        b: strip_rect.b - 7.0,
    };
    let next_r = RectF {
        l: strip_rect.r - 22.0,
        t: strip_rect.t + 7.0,
        r: strip_rect.r - 4.0,
        b: strip_rect.b - 7.0,
    };
    let act_y = SHADOW_PAD + 266.0;
    let act_h = 38.0;
    let clear_r = RectF {
        l: SHADOW_PAD + 10.0,
        t: act_y,
        r: SHADOW_PAD + 84.0,
        b: act_y + act_h,
    };
    let space_r = RectF {
        l: SHADOW_PAD + 90.0,
        t: act_y,
        r: SHADOW_PAD + 312.0,
        b: act_y + act_h,
    };
    let bksp_r = RectF {
        l: SHADOW_PAD + 318.0,
        t: act_y,
        r: SHADOW_PAD + 386.0,
        b: act_y + act_h,
    };
    let enter_r = RectF {
        l: SHADOW_PAD + 392.0,
        t: act_y,
        r: SHADOW_PAD + CARD_W - 10.0,
        b: act_y + act_h,
    };

    let mut new_btn_rects = vec![
        (ActionBtn::ToggleLayout, layout_btn),
        (ActionBtn::Close, close_btn),
        (ActionBtn::Clear, clear_r),
        (ActionBtn::Space, space_r),
        (ActionBtn::Backspace, bksp_r),
        (ActionBtn::Enter, enter_r),
    ];
    let mut new_cand_rects = Vec::new();
    if !g.state.candidates.is_empty() {
        let max_right = if g.state.total_pages > 1 {
            strip_rect.r - 48.0
        } else {
            strip_rect.r - 8.0
        };
        let mut cx = strip_rect.l + 8.0;
        for c in &g.state.candidates {
            let (tw, _) = g.renderer.measure_text(&g.fmt_cand, c.display_str());
            let iw = (tw + 20.0).max(38.0);
            if cx + iw > max_right {
                break;
            }
            new_cand_rects.push(RectF {
                l: cx,
                t: strip_rect.t + 5.0,
                r: cx + iw,
                b: strip_rect.b - 5.0,
            });
            cx += iw + 4.0;
        }
        if g.state.total_pages > 1 {
            new_btn_rects.push((ActionBtn::PrevPage, prev_r));
            new_btn_rects.push((ActionBtn::NextPage, next_r));
        }
    }
    g.btn_rects = new_btn_rects;
    g.cand_rects = new_cand_rects;

    let win_x = g.win_x;
    let win_y = g.win_y;

    g.renderer
        .render_to_layered_window(hwnd, win_x, win_y, px_w, px_h, dpi_scale, |rt, dwrite| unsafe {
            // Multi-layer soft ambient shadow
            for layer in (1..=4).rev() {
                let sp = layer as f32 * 3.0;
                let yo = layer as f32 * 1.8;
                let alpha = if dark {
                    0.12 / (layer as f32 * 0.65)
                } else {
                    0.075 / (layer as f32 * 0.65)
                };
                if let Ok(sh) = rt.CreateSolidColorBrush(&rgba(6, 10, 22, alpha), None) {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: SHADOW_PAD - sp * 0.45,
                                top: SHADOW_PAD + yo - sp * 0.25,
                                right: SHADOW_PAD + CARD_W + sp * 0.45,
                                bottom: SHADOW_PAD + CARD_H + yo + sp * 0.65,
                            },
                            radiusX: 18.0 + sp * 0.3,
                            radiusY: 18.0 + sp * 0.3,
                        },
                        &sh,
                    );
                }
            }

            // Main mobile keyboard body
            let card_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: SHADOW_PAD,
                    top: SHADOW_PAD,
                    right: SHADOW_PAD + CARD_W,
                    bottom: SHADOW_PAD + CARD_H,
                },
                radiusX: 18.0,
                radiusY: 18.0,
            };
            let body_bg = if dark {
                rgba(22, 26, 38, 0.96)
            } else {
                rgba(238, 241, 248, 0.97)
            };
            let body_bd = if dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.12)
            };
            if let Ok(b) = rt.CreateSolidColorBrush(&body_bg, None) {
                rt.FillRoundedRectangle(&card_rr, &b);
            }
            if let Ok(b) = rt.CreateSolidColorBrush(&body_bd, None) {
                rt.DrawRoundedRectangle(&card_rr, &b, 1.0, None);
            }

            // 1. Header bar (draggable)
            // Center drag pill
            if let Ok(pill_b) = rt.CreateSolidColorBrush(
                &if dark {
                    rgba(255, 255, 255, 0.22)
                } else {
                    rgba(15, 23, 42, 0.16)
                },
                None,
            ) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: SHADOW_PAD + CARD_W * 0.5 - 22.0,
                            top: SHADOW_PAD + 6.0,
                            right: SHADOW_PAD + CARD_W * 0.5 + 22.0,
                            bottom: SHADOW_PAD + 10.0,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    },
                    &pill_b,
                );
            }

            // Title + Live normalized coordinate readout
            let title_col = if dark {
                rgba(226, 232, 240, 0.92)
            } else {
                rgba(30, 41, 59, 0.92)
            };
            if let Ok(tb) = rt.CreateSolidColorBrush(&title_col, None) {
                let coord_txt = if let Some((hx, hy)) = g.hover_norm {
                    format!("ZIME 软键盘   @({:.3}, {:.3})", hx, hy)
                } else if let Some((tx, ty)) = g.last_tap_norm {
                    format!("ZIME 软键盘   最近 @({:.3}, {:.3})", tx, ty)
                } else {
                    "ZIME 软键盘   归一化坐标输入".to_string()
                };
                draw_text_in_rect(
                    rt,
                    dwrite,
                    &g.fmt_title,
                    &coord_txt,
                    &D2D_RECT_F {
                        left: SHADOW_PAD + 14.0,
                        top: hdr_y + 4.0,
                        right: SHADOW_PAD + 285.0,
                        bottom: hdr_y + 26.0,
                    },
                    &tb.into(),
                    false,
                );
            }

            // Layout toggle pill button
            let layout_lbl = if g.layout.name == "mobile" {
                "手机布局"
            } else if g.layout.name == "qwerty" {
                "PC布局"
            } else {
                "自定义"
            };
            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_small,
                layout_btn,
                layout_lbl,
                rgba(
                    99,
                    102,
                    241,
                    if g.hover_btn == Some(ActionBtn::ToggleLayout) {
                        0.34
                    } else {
                        0.20
                    },
                ),
                if dark {
                    rgba(199, 210, 254, 1.0)
                } else {
                    rgba(67, 56, 202, 1.0)
                },
                7.0,
            );

            // Close button
            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_title,
                close_btn,
                "×",
                if g.hover_btn == Some(ActionBtn::Close) {
                    rgba(239, 68, 68, 0.85)
                } else if dark {
                    rgba(255, 255, 255, 0.10)
                } else {
                    rgba(15, 23, 42, 0.08)
                },
                if g.hover_btn == Some(ActionBtn::Close) {
                    rgba(255, 255, 255, 1.0)
                } else if dark {
                    rgba(203, 213, 225, 0.9)
                } else {
                    rgba(51, 65, 85, 0.9)
                },
                7.0,
            );

            // 2. Integrated Mobile Candidate & Soft-Key Distribution Strip
            let strip_bg = if dark {
                rgba(15, 19, 30, 0.82)
            } else {
                rgba(255, 255, 255, 0.86)
            };
            if let Ok(sb) = rt.CreateSolidColorBrush(&strip_bg, None) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: strip_rect.d2d(),
                        radiusX: 10.0,
                        radiusY: 10.0,
                    },
                    &sb,
                );
            }

            if !g.state.candidates.is_empty() {
                for (i, (c, &cr)) in g.state.candidates.iter().zip(g.cand_rects.iter()).enumerate() {
                    let is_sel = i == g.state.selected_in_page;
                    let is_hov = g.hover_cand == Some(i);
                    let bg = if is_sel {
                        rgba(79, 70, 229, 0.94)
                    } else if is_hov {
                        if dark {
                            rgba(255, 255, 255, 0.12)
                        } else {
                            rgba(79, 70, 229, 0.12)
                        }
                    } else {
                        rgba(0, 0, 0, 0.0)
                    };
                    let fg = if is_sel {
                        rgba(255, 255, 255, 1.0)
                    } else if dark {
                        rgba(241, 245, 249, 0.95)
                    } else {
                        rgba(15, 23, 42, 0.95)
                    };
                    draw_pill_button(rt, dwrite, &g.fmt_cand, cr, c.display_str(), bg, fg, 8.0);
                }

                if g.state.total_pages > 1 {
                    let pbg = if dark {
                        rgba(255, 255, 255, 0.08)
                    } else {
                        rgba(15, 23, 42, 0.07)
                    };
                    let pfg = if dark {
                        rgba(203, 213, 225, 0.9)
                    } else {
                        rgba(71, 85, 105, 0.9)
                    };
                    draw_pill_button(rt, dwrite, &g.fmt_small, prev_r, "‹", pbg, pfg, 6.0);
                    draw_pill_button(rt, dwrite, &g.fmt_small, next_r, "›", pbg, pfg, 6.0);
                }
            } else {
                // Idle strip: show last spatial distribution or clean guidance
                let hint = if let Some(lt) = &g.state.last_touch {
                    let top_keys: String = lt
                        .soft_keys
                        .iter()
                        .take(3)
                        .map(|(k, lp)| {
                            format!("{}:{:.0}%", k.to_ascii_uppercase(), lp.exp() * 100.0)
                        })
                        .collect::<Vec<_>>()
                        .join("  ");
                    format!("触控 @({:.2},{:.2})  {}", lt.x, lt.y, top_keys)
                } else {
                    "点击下方任意区域，向 zime-core 输入归一化坐标 [0,1]×[0,1]".to_string()
                };
                let hcol = if dark {
                    rgba(148, 163, 184, 0.88)
                } else {
                    rgba(100, 116, 139, 0.92)
                };
                if let Ok(hb) = rt.CreateSolidColorBrush(&hcol, None) {
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_small,
                        &hint,
                        &strip_rect.d2d(),
                        &hb.into(),
                        false,
                    );
                }
            }

            // 3. Normalized [0.0, 1.0] x [0.0, 1.0] Smartphone Key Canvas
            let cv = g.canvas_rect;
            let cv_w = cv.w();
            let cv_h = cv.h();

            // Subtle normalized grid backdrop
            if let Ok(cv_bg) = rt.CreateSolidColorBrush(
                &if dark {
                    rgba(12, 16, 26, 0.45)
                } else {
                    rgba(203, 213, 225, 0.35)
                },
                None,
            ) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: cv.d2d(),
                        radiusX: 12.0,
                        radiusY: 12.0,
                    },
                    &cv_bg,
                );
            }

            // Find nearest key to hover point for responsive highlight
            let nearest_hover_key = g.hover_norm.and_then(|(hx, hy)| {
                g.layout
                    .nearest_keys(hx, hy, 0.85, 1)
                    .first()
                    .map(|&(k, _)| k)
            });

            if g.layout.keys.is_empty() {
                let empty_col = if dark {
                    rgba(148, 163, 184, 0.92)
                } else {
                    rgba(71, 85, 105, 0.92)
                };
                if let Ok(eb) = rt.CreateSolidColorBrush(&empty_col, None) {
                    let msg = "尚未下载空间键盘布局，请在「设置 → 扩展包资源中心」下载并应用";
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_small,
                        msg,
                        &cv.d2d(),
                        &eb.into(),
                        false,
                    );
                }
            }

            for k in &g.layout.keys {
                let kx = cv.l + ((k.x - k.width * 0.5) as f32) * cv_w + 2.5;
                let ky = cv.t + ((k.y - k.height * 0.5) as f32) * cv_h + 3.0;
                let kw = (k.width as f32) * cv_w - 5.0;
                let kh = (k.height as f32) * cv_h - 6.0;

                let is_hot = nearest_hover_key == Some(k.key);
                let is_pressed = is_hot && g.pressing_canvas;

                // Keycap drop lip (smartphone 3D keycap feel)
                if let Ok(lip) = rt.CreateSolidColorBrush(
                    &if dark {
                        rgba(0, 0, 0, 0.45)
                    } else {
                        rgba(15, 23, 42, 0.16)
                    },
                    None,
                ) {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: kx,
                                top: ky + 1.5,
                                right: kx + kw,
                                bottom: ky + kh + 1.5,
                            },
                            radiusX: 9.0,
                            radiusY: 9.0,
                        },
                        &lip,
                    );
                }

                let key_bg = if is_pressed {
                    rgba(79, 70, 229, 0.95)
                } else if is_hot {
                    if dark {
                        rgba(67, 76, 108, 0.95)
                    } else {
                        rgba(224, 231, 255, 0.98)
                    }
                } else if dark {
                    rgba(42, 48, 66, 0.95)
                } else {
                    rgba(255, 255, 255, 0.98)
                };
                let key_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: kx,
                        top: ky,
                        right: kx + kw,
                        bottom: ky + kh,
                    },
                    radiusX: 9.0,
                    radiusY: 9.0,
                };
                if let Ok(kb) = rt.CreateSolidColorBrush(&key_bg, None) {
                    rt.FillRoundedRectangle(&key_rr, &kb);
                }
                if is_hot {
                    if let Ok(kbd) = rt.CreateSolidColorBrush(&rgba(99, 102, 241, 0.65), None) {
                        rt.DrawRoundedRectangle(&key_rr, &kbd, 1.2, None);
                    }
                }

                // Primary letter
                let k_fg = if is_pressed {
                    rgba(255, 255, 255, 1.0)
                } else if dark {
                    rgba(241, 245, 249, 0.96)
                } else {
                    rgba(15, 23, 42, 0.95)
                };
                if let Ok(fb) = rt.CreateSolidColorBrush(&k_fg, None) {
                    let lbl = k.key.to_ascii_uppercase().to_string();
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_key,
                        &lbl,
                        &D2D_RECT_F {
                            left: kx,
                            top: ky + 4.0,
                            right: kx + kw,
                            bottom: ky + kh - 4.0,
                        },
                        &fb.into(),
                        false,
                    );
                }

                // Secondary hint (number mapping on top row or symbol mapping on n/m/;)
                let sub_hint: Option<String> = g
                    .number_hints
                    .get(&k.key)
                    .map(|d| d.to_string())
                    .or_else(|| g.symbol_hints.get(&k.key).cloned());
                if let Some(sh) = sub_hint {
                    let sub_col = if is_pressed {
                        rgba(199, 210, 254, 0.9)
                    } else if dark {
                        rgba(148, 163, 184, 0.72)
                    } else {
                        rgba(100, 116, 139, 0.78)
                    };
                    if let Ok(sb) = rt.CreateSolidColorBrush(&sub_col, None) {
                        draw_text_in_rect(
                            rt,
                            dwrite,
                            &g.fmt_sub,
                            &sh,
                            &D2D_RECT_F {
                                left: kx,
                                top: ky + 1.0,
                                right: kx + kw - 2.0,
                                bottom: ky + 15.0,
                            },
                            &sb.into(),
                            true,
                        );
                    }
                }
            }

            // Draw glowing touch point marker at last tapped normalized coordinate!
            if let Some((tx, ty)) = g.last_tap_norm {
                let px = cv.l + (tx as f32) * cv_w;
                let py = cv.t + (ty as f32) * cv_h;
                if let Ok(ring) = rt.CreateSolidColorBrush(&rgba(56, 189, 248, 0.32), None) {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: Vector2 { X: px, Y: py },
                            radiusX: 14.0,
                            radiusY: 14.0,
                        },
                        &ring,
                    );
                }
                if let Ok(dot) = rt.CreateSolidColorBrush(&rgba(99, 102, 241, 0.95), None) {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: Vector2 { X: px, Y: py },
                            radiusX: 4.5,
                            radiusY: 4.5,
                        },
                        &dot,
                    );
                }
            }

            // 4. Bottom Smartphone Action Row (清空 | 空格/上屏 | ⌫ | ↵)
            let fn_bg = |btn: ActionBtn| {
                if g.hover_btn == Some(btn) {
                    if dark {
                        rgba(71, 85, 105, 0.95)
                    } else {
                        rgba(203, 213, 225, 0.95)
                    }
                } else if dark {
                    rgba(51, 58, 78, 0.95)
                } else {
                    rgba(220, 226, 238, 0.95)
                }
            };
            let fn_fg = if dark {
                rgba(226, 232, 240, 0.96)
            } else {
                rgba(30, 41, 59, 0.95)
            };

            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_action,
                clear_r,
                "清空",
                fn_bg(ActionBtn::Clear),
                fn_fg,
                10.0,
            );

            let space_label = if let Some(first) = g.state.candidates.first() {
                format!("上屏「{}」", first.text)
            } else {
                "空  格".to_string()
            };
            let sp_bg = if g.hover_btn == Some(ActionBtn::Space) {
                if dark {
                    rgba(60, 68, 92, 0.98)
                } else {
                    rgba(235, 240, 252, 0.98)
                }
            } else if dark {
                rgba(42, 48, 66, 0.96)
            } else {
                rgba(255, 255, 255, 0.98)
            };
            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_action,
                space_r,
                &space_label,
                sp_bg,
                fn_fg,
                10.0,
            );
            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_action,
                bksp_r,
                "⌫",
                fn_bg(ActionBtn::Backspace),
                fn_fg,
                10.0,
            );
            draw_pill_button(
                rt,
                dwrite,
                &g.fmt_action,
                enter_r,
                "↵",
                if g.hover_btn == Some(ActionBtn::Enter) {
                    rgba(99, 102, 241, 1.0)
                } else {
                    rgba(79, 70, 229, 0.94)
                },
                rgba(255, 255, 255, 1.0),
                10.0,
            );
        });
}

fn draw_pill_button(
    rt: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    rect: RectF,
    label: &str,
    bg: D2D1_COLOR_F,
    fg: D2D1_COLOR_F,
    radius: f32,
) {
    unsafe {
        if bg.a > 0.001 {
            if let Ok(b) = rt.CreateSolidColorBrush(&bg, None) {
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: rect.d2d(),
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                );
            }
        }
        if let Ok(fb) = rt.CreateSolidColorBrush(&fg, None) {
            draw_text_in_rect(rt, dwrite, fmt, label, &rect.d2d(), &fb.into(), true);
        }
    }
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
        WM_NCHITTEST => return LRESULT(1), // HTCLIENT
        WM_MOUSEMOVE if !ptr.is_null() => {
            let mutex = &*ptr;
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut needs_redraw = false;
            if let Ok(mut g) = mutex.lock() {
                if g.dragging {
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    g.win_x = g.drag_start_win.0 + (cur.x - g.drag_start_cursor.x);
                    g.win_y = g.drag_start_win.1 + (cur.y - g.drag_start_cursor.y);
                    needs_redraw = true;
                } else {
                    let dx = mx / g.dpi_scale;
                    let dy = my / g.dpi_scale;
                    let new_norm = if g.canvas_rect.contains(dx, dy) {
                        let nx = ((dx - g.canvas_rect.l) / g.canvas_rect.w()).clamp(0.0, 1.0) as f64;
                        let ny = ((dy - g.canvas_rect.t) / g.canvas_rect.h()).clamp(0.0, 1.0) as f64;
                        Some((nx, ny))
                    } else {
                        None
                    };
                    let new_cand = g.cand_rects.iter().position(|r| r.contains(dx, dy));
                    let new_btn = g
                        .btn_rects
                        .iter()
                        .find(|(_, r)| r.contains(dx, dy))
                        .map(|(b, _)| *b);

                    if new_norm != g.hover_norm || new_cand != g.hover_cand || new_btn != g.hover_btn {
                        g.hover_norm = new_norm;
                        g.hover_cand = new_cand;
                        g.hover_btn = new_btn;
                        needs_redraw = true;
                    }
                }
            }
            if needs_redraw {
                render_soft_keyboard(hwnd, mutex);
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE_MSG if !ptr.is_null() => {
            let mutex = &*ptr;
            if let Ok(mut g) = mutex.lock() {
                g.hover_norm = None;
                g.hover_cand = None;
                g.hover_btn = None;
                g.pressing_canvas = false;
            }
            render_soft_keyboard(hwnd, mutex);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN if !ptr.is_null() => {
            let mutex = &*ptr;
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;

            enum ClickOutcome {
                None,
                StartDrag,
                PressCanvas,
                Candidate(SharedEngine, usize),
                Button(SharedEngine, ActionBtn),
            }

            let outcome = if let Ok(mut g) = mutex.lock() {
                let dx = mx / g.dpi_scale;
                let dy = my / g.dpi_scale;

                if let Some((btn, _)) = g.btn_rects.iter().find(|(_, r)| r.contains(dx, dy)).copied() {
                    ClickOutcome::Button(g.engine.clone(), btn)
                } else if let Some(slot) = g.cand_rects.iter().position(|r| r.contains(dx, dy)) {
                    ClickOutcome::Candidate(g.engine.clone(), slot)
                } else if g.canvas_rect.contains(dx, dy) {
                    let nx = ((dx - g.canvas_rect.l) / g.canvas_rect.w()).clamp(0.0, 1.0) as f64;
                    let ny = ((dy - g.canvas_rect.t) / g.canvas_rect.h()).clamp(0.0, 1.0) as f64;
                    g.pressing_canvas = true;
                    g.hover_norm = Some((nx, ny));
                    ClickOutcome::PressCanvas
                } else if g.header_rect.contains(dx, dy) {
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    g.dragging = true;
                    g.drag_start_cursor = cur;
                    g.drag_start_win = (g.win_x, g.win_y);
                    ClickOutcome::StartDrag
                } else {
                    ClickOutcome::None
                }
            } else {
                ClickOutcome::None
            };

            match outcome {
                ClickOutcome::StartDrag | ClickOutcome::PressCanvas => {
                    SetCapture(hwnd);
                    render_soft_keyboard(hwnd, mutex);
                }
                ClickOutcome::Candidate(eng, slot) => {
                    if let Ok(mut mgr) = eng.lock() {
                        mgr.select_page_candidate_external(slot);
                    }
                }
                ClickOutcome::Button(eng, btn) => match btn {
                    ActionBtn::Close => {
                        if let Ok(mut g) = mutex.lock() {
                            g.visible = false;
                        }
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    ActionBtn::ToggleLayout => {
                        if let Ok(mut mgr) = eng.lock() {
                            let next = if mgr.keyboard_layout().name == "mobile" {
                                "qwerty"
                            } else {
                                "mobile"
                            };
                            let _ = mgr.set_layout_by_name(next);
                        }
                    }
                    ActionBtn::Clear => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.soft_clear();
                        }
                    }
                    ActionBtn::Space => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.soft_space();
                        }
                    }
                    ActionBtn::Backspace => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.soft_backspace();
                        }
                    }
                    ActionBtn::Enter => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.soft_enter();
                        }
                    }
                    ActionBtn::PrevPage => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.turn_page_external(-1);
                        }
                    }
                    ActionBtn::NextPage => {
                        if let Ok(mut mgr) = eng.lock() {
                            mgr.turn_page_external(1);
                        }
                    }
                },
                ClickOutcome::None => {}
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP if !ptr.is_null() => {
            let mutex = &*ptr;
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut touch_commit: Option<(SharedEngine, f64, f64)> = None;

            if let Ok(mut g) = mutex.lock() {
                if g.dragging {
                    g.dragging = false;
                    let _ = ReleaseCapture();
                } else if g.pressing_canvas {
                    g.pressing_canvas = false;
                    let _ = ReleaseCapture();
                    let dx = mx / g.dpi_scale;
                    let dy = my / g.dpi_scale;
                    let nx = ((dx - g.canvas_rect.l) / g.canvas_rect.w()).clamp(0.0, 1.0) as f64;
                    let ny = ((dy - g.canvas_rect.t) / g.canvas_rect.h()).clamp(0.0, 1.0) as f64;
                    g.last_tap_norm = Some((nx, ny));
                    touch_commit = Some((g.engine.clone(), nx, ny));
                }
            }

            if let Some((eng, nx, ny)) = touch_commit {
                if let Ok(mut mgr) = eng.lock() {
                    mgr.push_soft_touch(nx, ny);
                }
                render_soft_keyboard(hwnd, mutex);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
