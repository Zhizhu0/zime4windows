use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM,
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetWindowLongPtrW, LoadCursorW, RegisterClassExW,
    SetWindowLongPtrW, ShowWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MA_NOACTIVATE,
    SW_HIDE, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_numerics::Vector2;
use zime_core::ChannelKind;

const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

use crate::d2d_render::{draw_text_in_rect, rgba, D2dRenderer};
use crate::protocol::CandidateViewState;
use crate::session::SharedEngine;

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

#[derive(Clone, Copy)]
struct HitRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl HitRect {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

struct CandidateInner {
    engine: SharedEngine,
    state: CandidateViewState,
    cand_rects: Vec<HitRect>,
    ai_rect: Option<HitRect>,
    prev_rect: Option<HitRect>,
    next_rect: Option<HitRect>,
    hover_cand: Option<usize>,
    dpi_scale: f32,
    renderer: D2dRenderer,
    fmt_preedit: IDWriteTextFormat,
    fmt_badge: IDWriteTextFormat,
    fmt_cand: IDWriteTextFormat,
    fmt_idx: IDWriteTextFormat,
    fmt_page: IDWriteTextFormat,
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
            let fmt_preedit = renderer.create_text_format(14.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, false)?;
            let fmt_badge = renderer.create_text_format(11.0, DWRITE_FONT_WEIGHT_BOLD, true)?;
            let fmt_cand = renderer.create_text_format(16.0, DWRITE_FONT_WEIGHT_MEDIUM, false)?;
            let fmt_idx = renderer.create_text_format(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, true)?;
            let fmt_page = renderer.create_text_format(12.0, DWRITE_FONT_WEIGHT_REGULAR, true)?;

            let inner = Box::new(Mutex::new(CandidateInner {
                engine,
                state: CandidateViewState::default(),
                cand_rects: Vec::new(),
                ai_rect: None,
                prev_rect: None,
                next_rect: None,
                hover_cand: None,
                dpi_scale: 1.0,
                renderer,
                fmt_preedit,
                fmt_badge,
                fmt_cand,
                fmt_idx,
                fmt_page,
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
        }
        render_candidate_window(self.hwnd, &self.inner);
    }
}

fn channel_color(ch: ChannelKind) -> D2D1_COLOR_F {
    match ch {
        ChannelKind::Shuangpin => rgba(99, 102, 241, 1.0), // Indigo
        ChannelKind::Quanpin => rgba(14, 165, 233, 1.0),   // Sky
        ChannelKind::Jianpin => rgba(20, 184, 166, 1.0),   // Teal
        ChannelKind::Number => rgba(245, 158, 11, 1.0),    // Amber
        ChannelKind::English => rgba(16, 185, 129, 1.0),   // Emerald
        ChannelKind::Symbol => rgba(236, 72, 153, 1.0),    // Rose
        ChannelKind::Raw => rgba(148, 163, 184, 1.0),      // Slate
    }
}

fn scheme_display_name(s: &str) -> &str {
    match s.to_ascii_lowercase().as_str() {
        "" => "",
        "xiaohe" => "小鹤",
        "ziranma" => "自然码",
        "microsoft" => "微软",
        "sougou" => "搜狗",
        "abc" => "智能ABC",
        "quanpin" => "全拼",
        "jianpin" => "简拼",
        "t9" => "九键",
        "english" => "英文",
        _ => s,
    }
}

fn render_candidate_window(hwnd: HWND, inner_mutex: &Mutex<CandidateInner>) {
    let Ok(mut g) = inner_mutex.lock() else {
        return;
    };
    if !g.state.visible || g.state.raw_display.is_empty() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }

    let dark = system_is_dark_mode();
    let caret_pt = POINT {
        x: g.state.caret[0],
        y: g.state.caret[1],
    };

    // Determine monitor work area and DPI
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

    // Layout dimensions in DIPs (device-independent pixels)
    let shadow_pad = 14.0f32;
    let card_pad_x = 14.0f32;
    let card_pad_y = 10.0f32;
    let top_row_h = 26.0f32;
    let divider_gap = 8.0f32;
    let cand_row_h = 34.0f32;

    let scheme_label_owned = scheme_display_name(&g.state.active_scheme).to_string();
    let badge_w = if scheme_label_owned.is_empty() {
        0.0
    } else {
        (g.renderer.measure_text(&g.fmt_badge, &scheme_label_owned).0 + 16.0).max(40.0)
    };
    let single_badge_w = if g.state.single_char_only { 40.0 } else { 0.0 };

    let committed_w = if g.state.committed_prefix.is_empty() {
        0.0
    } else {
        g.renderer.measure_text(&g.fmt_preedit, &g.state.committed_prefix).0 + 12.0
    };
    let preview_cand = g
        .state
        .candidates
        .get(g.state.selected_in_page)
        .filter(|c| !c.segments.is_empty())
        .or_else(|| g.state.candidates.first());
    let tail_preview = preview_cand.map(|c| c.text.as_str()).unwrap_or("");
    let preedit_str = format!("{}   {}", g.state.raw_display, tail_preview);
    let (preedit_w, _) = g.renderer.measure_text(&g.fmt_preedit, &preedit_str);

    let ai_pill_label = g
        .state
        .ai_suggestion
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("Tab ✦ {}", s));
    let ai_pill_w = ai_pill_label
        .as_deref()
        .map(|lbl| g.renderer.measure_text(&g.fmt_badge, lbl).0 + 18.0)
        .unwrap_or(0.0);

    let page_controls_w = if g.state.total_pages > 1 { 78.0 } else { 0.0 };
    let top_content_w = badge_w
        + if g.state.single_char_only { single_badge_w + 6.0 } else { 0.0 }
        + 10.0
        + committed_w
        + preedit_w
        + 18.0
        + if ai_pill_w > 0.0 { ai_pill_w + 10.0 } else { 0.0 }
        + page_controls_w;

    // Measure candidates horizontally
    let mut cand_widths = Vec::with_capacity(g.state.candidates.len());
    let mut total_cand_w = 0.0f32;
    for (i, c) in g.state.candidates.iter().enumerate() {
        let (tw, _) = g.renderer.measure_text(&g.fmt_cand, c.display_str());
        let item_w = 24.0 + tw + 18.0; // index badge + text + padding
        cand_widths.push(item_w);
        total_cand_w += item_w;
        if i + 1 < g.state.candidates.len() {
            total_cand_w += 6.0;
        }
    }

    let card_w = top_content_w.max(total_cand_w).max(200.0) + card_pad_x * 2.0;
    let card_h = card_pad_y * 2.0 + top_row_h + divider_gap + cand_row_h;

    let win_w_dip = card_w + shadow_pad * 2.0;
    let win_h_dip = card_h + shadow_pad * 2.0;
    let px_w = (win_w_dip * dpi_scale).ceil() as i32;
    let px_h = (win_h_dip * dpi_scale).ceil() as i32;

    // Position right below the caret, flipping above if near bottom edge
    let mut win_x = g.state.caret[0] - (shadow_pad * dpi_scale) as i32;
    let caret_bottom = g.state.caret[1] + g.state.caret[3].max(20) + (6.0 * dpi_scale) as i32;
    let mut win_y = caret_bottom - (shadow_pad * dpi_scale) as i32;

    if win_x + px_w > work_rect.right {
        win_x = (work_rect.right - px_w).max(work_rect.left);
    }
    if win_x < work_rect.left {
        win_x = work_rect.left;
    }
    if win_y + px_h > work_rect.bottom {
        let above = g.state.caret[1] - px_h + (shadow_pad * dpi_scale) as i32 - (4.0 * dpi_scale) as i32;
        win_y = above.max(work_rect.top);
    }
    if win_y < work_rect.top {
        win_y = work_rect.top;
    }

    // Pre-compute interactive hit rects before drawing so the draw closure only borrows `&g`.
    let top_y = shadow_pad + card_pad_y;
    let cand_y = top_y + top_row_h + divider_gap;
    let right_edge = shadow_pad + card_w - card_pad_x;
    if g.state.total_pages > 1 {
        g.prev_rect = Some(HitRect {
            left: right_edge - 74.0,
            top: top_y + 2.0,
            right: right_edge - 56.0,
            bottom: top_y + top_row_h - 2.0,
        });
        g.next_rect = Some(HitRect {
            left: right_edge - 18.0,
            top: top_y + 2.0,
            right: right_edge,
            bottom: top_y + top_row_h - 2.0,
        });
    } else {
        g.prev_rect = None;
        g.next_rect = None;
    }
    if ai_pill_w > 0.0 {
        let ai_right = if let Some(prev_r) = g.prev_rect {
            prev_r.left - 8.0
        } else {
            right_edge
        };
        g.ai_rect = Some(HitRect {
            left: ai_right - ai_pill_w,
            top: top_y + 2.0,
            right: ai_right,
            bottom: top_y + top_row_h - 2.0,
        });
    } else {
        g.ai_rect = None;
    }

    let mut new_cand_rects = Vec::with_capacity(g.state.candidates.len());
    let mut layout_cx = shadow_pad + card_pad_x;
    for &iw in &cand_widths {
        new_cand_rects.push(HitRect {
            left: layout_cx,
            top: cand_y,
            right: layout_cx + iw,
            bottom: cand_y + cand_row_h,
        });
        layout_cx += iw + 6.0;
    }
    g.cand_rects = new_cand_rects;

    g.renderer
        .render_to_layered_window(hwnd, win_x, win_y, px_w, px_h, dpi_scale, |rt, dwrite| unsafe {
            // Soft layered drop shadow
            for layer in (1..=4).rev() {
                let spread = layer as f32 * 2.5;
                let y_off = layer as f32 * 1.4;
                let alpha = if dark {
                    0.095 / (layer as f32 * 0.65)
                } else {
                    0.065 / (layer as f32 * 0.65)
                };
                if let Ok(sh_brush) = rt.CreateSolidColorBrush(&rgba(8, 12, 24, alpha), None) {
                    let rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: shadow_pad - spread * 0.5,
                            top: shadow_pad + y_off - spread * 0.3,
                            right: shadow_pad + card_w + spread * 0.5,
                            bottom: shadow_pad + card_h + y_off + spread * 0.7,
                        },
                        radiusX: 14.0 + spread * 0.3,
                        radiusY: 14.0 + spread * 0.3,
                    };
                    rt.FillRoundedRectangle(&rr, &sh_brush);
                }
            }

            // Main glass card
            let card_rect = D2D_RECT_F {
                left: shadow_pad,
                top: shadow_pad,
                right: shadow_pad + card_w,
                bottom: shadow_pad + card_h,
            };
            let card_rr = D2D1_ROUNDED_RECT {
                rect: card_rect,
                radiusX: 13.0,
                radiusY: 13.0,
            };
            let bg_col = if dark {
                rgba(24, 28, 40, 0.96)
            } else {
                rgba(252, 253, 255, 0.97)
            };
            let border_col = if dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.11)
            };
            if let Ok(bg_brush) = rt.CreateSolidColorBrush(&bg_col, None) {
                rt.FillRoundedRectangle(&card_rr, &bg_brush);
            }
            if let Ok(bd_brush) = rt.CreateSolidColorBrush(&border_col, None) {
                rt.DrawRoundedRectangle(&card_rr, &bd_brush, 1.0, None);
            }

            // Top Row: Scheme / mode badge pill (omitted when empty)
            let mut cur_x = shadow_pad + card_pad_x;
            if !scheme_label_owned.is_empty() && badge_w > 0.0 {
                let badge_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: cur_x,
                        top: top_y + 2.0,
                        right: cur_x + badge_w,
                        bottom: top_y + top_row_h - 2.0,
                    },
                    radiusX: 7.0,
                    radiusY: 7.0,
                };
                if let Ok(b_bg) = rt.CreateSolidColorBrush(&rgba(99, 102, 241, 0.20), None) {
                    rt.FillRoundedRectangle(&badge_rr, &b_bg);
                }
                if let Ok(b_fg) = rt.CreateSolidColorBrush(
                    &if dark {
                        rgba(165, 180, 252, 1.0)
                    } else {
                        rgba(79, 70, 229, 1.0)
                    },
                    None,
                ) {
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_badge,
                        &scheme_label_owned,
                        &badge_rr.rect,
                        &b_fg.into(),
                        false,
                    );
                }
                cur_x += badge_w + 6.0;
            }

            // Optional single-char filter badge ('单字')
            if g.state.single_char_only {
                let s_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: cur_x,
                        top: top_y + 2.0,
                        right: cur_x + single_badge_w,
                        bottom: top_y + top_row_h - 2.0,
                    },
                    radiusX: 7.0,
                    radiusY: 7.0,
                };
                if let Ok(sb_bg) = rt.CreateSolidColorBrush(&rgba(245, 158, 11, 0.22), None) {
                    rt.FillRoundedRectangle(&s_rr, &sb_bg);
                }
                if let Ok(sb_fg) = rt.CreateSolidColorBrush(
                    &if dark {
                        rgba(253, 224, 71, 1.0)
                    } else {
                        rgba(180, 83, 9, 1.0)
                    },
                    None,
                ) {
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_badge,
                        "单字",
                        &s_rr.rect,
                        &sb_fg.into(),
                        false,
                    );
                }
                cur_x += single_badge_w + 8.0;
            } else {
                cur_x += 4.0;
            }

            // Partially committed prefix (highlighted in Emerald during incremental selection)
            if !g.state.committed_prefix.is_empty() {
                let c_col = if dark {
                    rgba(52, 211, 153, 1.0)
                } else {
                    rgba(5, 150, 105, 1.0)
                };
                if let Ok(c_brush) = rt.CreateSolidColorBrush(&c_col, None) {
                    let (cw, _) =
                        g.renderer.measure_text(&g.fmt_preedit, &g.state.committed_prefix);
                    let c_rect = D2D_RECT_F {
                        left: cur_x,
                        top: top_y,
                        right: cur_x + cw + 4.0,
                        bottom: top_y + top_row_h,
                    };
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_preedit,
                        &g.state.committed_prefix,
                        &c_rect,
                        &c_brush.into(),
                        true,
                    );
                    cur_x += cw + 8.0;
                }
            }

            // Preedit raw + channel-colored underline segments
            let raw_col = if dark {
                rgba(226, 232, 240, 0.92)
            } else {
                rgba(30, 41, 59, 0.90)
            };
            if let Ok(raw_brush) = rt.CreateSolidColorBrush(&raw_col, None) {
                let (rw, _) = g.renderer.measure_text(&g.fmt_preedit, &g.state.raw_display);
                let r_rect = D2D_RECT_F {
                    left: cur_x,
                    top: top_y,
                    right: cur_x + rw + 6.0,
                    bottom: top_y + top_row_h,
                };
                draw_text_in_rect(
                    rt,
                    dwrite,
                    &g.fmt_preedit,
                    &g.state.raw_display,
                    &r_rect,
                    &raw_brush.into(),
                    true,
                );
                cur_x += rw + 10.0;
            }

            // Draw channel dots from the currently highlighted candidate's segments
            let preview_cand = g
                .state
                .candidates
                .get(g.state.selected_in_page)
                .filter(|c| !c.segments.is_empty())
                .or_else(|| g.state.candidates.first());
            if let Some(first_cand) = preview_cand {
                let mut seg_x = cur_x;
                for seg in &first_cand.segments {
                    let col = channel_color(seg.channel);
                    if let Ok(seg_brush) = rt.CreateSolidColorBrush(&col, None) {
                        let (sw, _) = g.renderer.measure_text(&g.fmt_preedit, &seg.text);
                        let s_rect = D2D_RECT_F {
                            left: seg_x,
                            top: top_y,
                            right: seg_x + sw + 4.0,
                            bottom: top_y + top_row_h - 2.0,
                        };
                        draw_text_in_rect(
                            rt,
                            dwrite,
                            &g.fmt_preedit,
                            &seg.text,
                            &s_rect,
                            &seg_brush.clone().into(),
                            true,
                        );
                        // Crisp 2px channel accent underline
                        rt.DrawLine(
                            Vector2 {
                                X: seg_x,
                                Y: top_y + top_row_h - 1.5,
                            },
                            Vector2 {
                                X: seg_x + sw,
                                Y: top_y + top_row_h - 1.5,
                            },
                            &seg_brush,
                            1.8,
                            None,
                        );
                        seg_x += sw + 4.0;
                    }
                }
            }

            // Dedicated Phase 3 AI suggestion pill (`Tab ✦ ...`) on the preedit row right before `<`
            if let (Some(ai_r), Some(lbl)) = (g.ai_rect, ai_pill_label.as_deref()) {
                let ai_bg = if dark {
                    rgba(99, 102, 241, 0.24)
                } else {
                    rgba(99, 102, 241, 0.12)
                };
                let ai_border = if dark {
                    rgba(129, 140, 248, 0.45)
                } else {
                    rgba(99, 102, 241, 0.35)
                };
                let ai_fg = if dark {
                    rgba(199, 210, 254, 1.0)
                } else {
                    rgba(67, 56, 202, 1.0)
                };
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: ai_r.left,
                        top: ai_r.top,
                        right: ai_r.right,
                        bottom: ai_r.bottom,
                    },
                    radiusX: 6.0,
                    radiusY: 6.0,
                };
                if let Ok(bg_b) = rt.CreateSolidColorBrush(&ai_bg, None) {
                    rt.FillRoundedRectangle(&rr, &bg_b);
                }
                if let Ok(bd_b) = rt.CreateSolidColorBrush(&ai_border, None) {
                    rt.DrawRoundedRectangle(&rr, &bd_b, 1.0, None);
                }
                if let Ok(fg_b) = rt.CreateSolidColorBrush(&ai_fg, None) {
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_badge,
                        lbl,
                        &rr.rect,
                        &fg_b.into(),
                        false,
                    );
                }
            }

            // Page controls (< 1/3 >) on top right
            if let (Some(prev_r), Some(next_r)) = (g.prev_rect, g.next_rect) {
                let page_col = if dark {
                    rgba(148, 163, 184, 0.9)
                } else {
                    rgba(100, 116, 139, 0.9)
                };
                if let Ok(p_brush) = rt.CreateSolidColorBrush(&page_col, None) {
                    let p_brush_base: windows::Win32::Graphics::Direct2D::ID2D1Brush =
                        p_brush.into();
                    let pg_str = format!("{}/{}", g.state.page + 1, g.state.total_pages);
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_page,
                        "‹",
                        &D2D_RECT_F {
                            left: prev_r.left,
                            top: prev_r.top,
                            right: prev_r.right,
                            bottom: prev_r.bottom,
                        },
                        &p_brush_base,
                        false,
                    );
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_page,
                        &pg_str,
                        &D2D_RECT_F {
                            left: prev_r.right,
                            top: top_y + 2.0,
                            right: next_r.left,
                            bottom: top_y + top_row_h - 2.0,
                        },
                        &p_brush_base,
                        false,
                    );
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_page,
                        "›",
                        &D2D_RECT_F {
                            left: next_r.left,
                            top: next_r.top,
                            right: next_r.right,
                            bottom: next_r.bottom,
                        },
                        &p_brush_base,
                        false,
                    );
                }
            }

            // Subtle horizontal divider
            let div_y = top_y + top_row_h + divider_gap * 0.5;
            let div_col = if dark {
                rgba(255, 255, 255, 0.08)
            } else {
                rgba(15, 23, 42, 0.07)
            };
            if let Ok(div_brush) = rt.CreateSolidColorBrush(&div_col, None) {
                rt.DrawLine(
                    Vector2 {
                        X: shadow_pad + card_pad_x,
                        Y: div_y,
                    },
                    Vector2 {
                        X: shadow_pad + card_w - card_pad_x,
                        Y: div_y,
                    },
                    &div_brush,
                    1.0,
                    None,
                );
            }

            // Candidate Row
            for (i, (cand, hr)) in g.state.candidates.iter().zip(g.cand_rects.iter()).enumerate() {
                let rect = D2D_RECT_F {
                    left: hr.left,
                    top: hr.top,
                    right: hr.right,
                    bottom: hr.bottom,
                };
                let cx = hr.left;
                let iw = hr.right - hr.left;
                let is_sel = i == g.state.selected_in_page;
                let is_hov = g.hover_cand == Some(i);

                if is_sel || is_hov {
                    let fill_col = if is_sel {
                        rgba(79, 70, 229, 0.94) // Rich Indigo active pill
                    } else if dark {
                        rgba(255, 255, 255, 0.09)
                    } else {
                        rgba(99, 102, 241, 0.10)
                    };
                    if let Ok(pill_brush) = rt.CreateSolidColorBrush(&fill_col, None) {
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect,
                                radiusX: 8.5,
                                radiusY: 8.5,
                            },
                            &pill_brush,
                        );
                    }
                }

                // Index number
                let idx_col = if is_sel {
                    rgba(224, 231, 255, 0.92)
                } else if dark {
                    rgba(148, 163, 184, 0.85)
                } else {
                    rgba(100, 116, 139, 0.85)
                };
                if let Ok(idx_brush) = rt.CreateSolidColorBrush(&idx_col, None) {
                    let idx_str = (i + 1).to_string();
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_idx,
                        &idx_str,
                        &D2D_RECT_F {
                            left: cx + 5.0,
                            top: cand_y,
                            right: cx + 22.0,
                            bottom: cand_y + cand_row_h,
                        },
                        &idx_brush.into(),
                        false,
                    );
                }

                // Candidate text (accent tint for inline setting command candidates)
                let txt_col = if is_sel {
                    rgba(255, 255, 255, 1.0)
                } else if cand.action.is_some() {
                    if dark {
                        rgba(129, 140, 248, 0.98)
                    } else {
                        rgba(79, 70, 229, 0.96)
                    }
                } else if dark {
                    rgba(241, 245, 249, 0.96)
                } else {
                    rgba(15, 23, 42, 0.95)
                };
                if let Ok(txt_brush) = rt.CreateSolidColorBrush(&txt_col, None) {
                    draw_text_in_rect(
                        rt,
                        dwrite,
                        &g.fmt_cand,
                        cand.display_str(),
                        &D2D_RECT_F {
                            left: cx + 23.0,
                            top: cand_y,
                            right: cx + iw - 6.0,
                            bottom: cand_y + cand_row_h,
                        },
                        &txt_brush.into(),
                        true,
                    );
                }
            }
        });
}

unsafe extern "system" fn cand_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => return LRESULT(1), // HTCLIENT so clicks reach us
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
                    let new_hov = g.cand_rects.iter().position(|r| r.contains(dx, dy));
                    if new_hov != g.hover_cand {
                        g.hover_cand = new_hov;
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
                    if let Some(slot) = g.cand_rects.iter().position(|r| r.contains(dx, dy)) {
                        Some((g.engine.clone(), 0, slot))
                    } else if g.ai_rect.map(|r| r.contains(dx, dy)).unwrap_or(false) {
                        Some((g.engine.clone(), 2, 0))
                    } else if g.prev_rect.map(|r| r.contains(dx, dy)).unwrap_or(false) {
                        Some((g.engine.clone(), -1, 0))
                    } else if g.next_rect.map(|r| r.contains(dx, dy)).unwrap_or(false) {
                        Some((g.engine.clone(), 1, 0))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((eng, kind, slot)) = action {
                    if let Ok(mut mgr) = eng.lock() {
                        match kind {
                            0 => mgr.select_page_candidate_external(slot),
                            2 => mgr.commit_ai_suggestion_external(),
                            -1 => mgr.turn_page_external(-1),
                            1 => mgr.turn_page_external(1),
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
