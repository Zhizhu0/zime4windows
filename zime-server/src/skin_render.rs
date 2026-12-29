use std::path::Path;

use windows::core::Interface;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, D2D1_ELLIPSE, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::IDWriteFactory;
use windows_numerics::{Matrix3x2, Vector2};
use zime_core::{ChannelKind, KeyboardLayout};
use zime_runtime::skin::{
    eval_animation, eval_bool, eval_template, render_svg_template, BackgroundDef, FontStyle,
    NodeStyle, NodeStyleOverride, NodeType, PositionMode, RadiusDef, SkinContext, SkinNode,
    SkinPackage, SkinTokens, SurfaceDef, VisibleValue,
};
use zime_runtime::{PunctuationMode, ScriptMode};

use crate::d2d_render::{draw_text_in_rect, measure_text_with_emoji, D2dRenderer};
use crate::protocol::CandidateViewState;
use crate::skin_media::{
    bgra_premul_to_png, create_bg_brush, draw_border, draw_shadows, resolve_d2d_color,
    upload_bgra_bitmap, MediaCache,
};

#[derive(Debug, Clone)]
pub struct HitRegion {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub kind: HitKind,
}

impl HitRegion {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitKind {
    Candidate(usize),
    ExpandedCandidate {
        page: usize,
        slot: usize,
        flat_idx: usize,
    },
    AiSuggestion,
    PrevPage,
    NextPage,
    Action(String),
    DragWindow,
    KbCanvas,
}

pub struct SurfaceFrameInfo {
    pub win_w_dip: f32,
    pub win_h_dip: f32,
    pub card_origin_x: f32,
    pub card_origin_y: f32,
    pub card_w: f32,
    pub card_h: f32,
    pub hits: Vec<HitRegion>,
    pub kb_canvas_rect: Option<D2D_RECT_F>,
}

pub struct RenderState<'a> {
    pub view: &'a CandidateViewState,
    pub is_dark: bool,
    pub time_ms: u64,
    pub skin_dir: Option<&'a Path>,
    pub hover_cand: Option<usize>,
    pub hover_action: Option<&'a str>,
    pub punctuation_mode: PunctuationMode,
    pub script_mode: ScriptMode,
    pub today_chars: u64,
    pub wpm: u32,
    pub kb_layout: Option<&'a KeyboardLayout>,
    pub kb_hover_norm: Option<(f64, f64)>,
    pub kb_last_tap_norm: Option<(f64, f64)>,
    pub kb_pressing: bool,
}

pub fn scheme_display_name(s: &str) -> &str {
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

pub fn build_skin_context(rs: &RenderState<'_>) -> SkinContext {
    let mut ctx = SkinContext {
        is_dark: rs.is_dark,
        time_sec: rs.time_ms as f64 / 1000.0,
        ..Default::default()
    };
    ctx.set_str("state.active_scheme", scheme_display_name(&rs.view.active_scheme));
    ctx.set_str("state.active_layout", &rs.view.active_layout);
    ctx.set_bool("state.single_char_only", rs.view.single_char_only);
    ctx.set_bool("state.passthrough", rs.view.passthrough);
    ctx.set_str("state.committed_prefix", &rs.view.committed_prefix);
    ctx.set_str("state.raw_display", &rs.view.raw_display);
    ctx.set_str(
        "state.ai_suggestion",
        rs.view.ai_suggestion.as_deref().unwrap_or(""),
    );
    ctx.set_num("state.page", rs.view.page as f64);
    ctx.set_num("state.page_num", (rs.view.page + 1) as f64);
    ctx.set_num("state.total_pages", rs.view.total_pages as f64);
    ctx.set_bool(
        "state.is_zh_punct",
        rs.punctuation_mode == PunctuationMode::Chinese,
    );
    ctx.set_bool(
        "state.is_traditional",
        rs.script_mode == ScriptMode::Traditional,
    );
    ctx.set_num("stats.today_chars", rs.today_chars as f64);
    ctx.set_num("stats.wpm", rs.wpm as f64);
    ctx
}

fn is_visible(node: &SkinNode, ctx: &SkinContext, tokens: &SkinTokens) -> bool {
    match &node.visible {
        VisibleValue::Bool(b) => *b,
        VisibleValue::Expr(expr) => eval_bool(expr, ctx, tokens),
    }
}

fn channel_hex<'a>(ch: ChannelKind, surface: &'a SurfaceDef) -> &'a str {
    let key = match ch {
        ChannelKind::Shuangpin => "shuangpin",
        ChannelKind::Quanpin => "quanpin",
        ChannelKind::Jianpin => "jianpin",
        ChannelKind::Number => "number",
        ChannelKind::English => "english",
        ChannelKind::Symbol => "symbol",
        ChannelKind::Raw => "raw",
    };
    surface
        .channel_colors
        .get(key)
        .map(|s| s.as_str())
        .unwrap_or(match ch {
            ChannelKind::Shuangpin => "#6366F1",
            ChannelKind::Quanpin => "#0EA5E9",
            ChannelKind::Jianpin => "#14B8A6",
            ChannelKind::Number => "#F59E0B",
            ChannelKind::English => "#10B981",
            ChannelKind::Symbol => "#EC4899",
            ChannelKind::Raw => "#94A3B8",
        })
}

fn pad(node: &SkinNode) -> [f32; 4] {
    node.layout.padding.unwrap_or([0.0, 0.0, 0.0, 0.0])
}
fn margin(node: &SkinNode) -> [f32; 4] {
    node.layout.margin.unwrap_or([0.0, 0.0, 0.0, 0.0])
}

/// Compute intrinsic size of a node in DIPs.
fn measure_node(
    node: &SkinNode,
    surface: &SurfaceDef,
    skin: &SkinPackage,
    tokens: &SkinTokens,
    ctx: &SkinContext,
    rs: &RenderState<'_>,
    dwrite: &IDWriteFactory,
    cache: &mut MediaCache,
) -> (f32, f32) {
    if !is_visible(node, ctx, tokens) {
        return (0.0, 0.0);
    }
    let p = pad(node);
    let m = margin(node);
    let gap = node.layout.gap.unwrap_or(0.0);

    let (iw, ih) = match node.node_type {
        NodeType::Divider => (
            node.layout.width.unwrap_or(1.0),
            node.layout.height.unwrap_or(1.0),
        ),
        NodeType::Box | NodeType::Stack | NodeType::Shape | NodeType::Image | NodeType::AnimatedImage | NodeType::Svg => {
            let mut w = node.layout.width.unwrap_or(0.0);
            let mut h = node.layout.height.unwrap_or(0.0);
            for ch in &node.children {
                if ch.layout.position == PositionMode::Absolute {
                    continue;
                }
                let (cw, chh) = measure_node(ch, surface, skin, tokens, ctx, rs, dwrite, cache);
                w = w.max(cw + p[1] + p[3]);
                h = h.max(chh + p[0] + p[2]);
            }
            (w, h)
        }
        NodeType::Row => {
            let mut sum_w = 0.0f32;
            let mut max_h = 0.0f32;
            let mut count = 0usize;
            for ch in &node.children {
                if ch.layout.position == PositionMode::Absolute || !is_visible(ch, ctx, tokens) {
                    continue;
                }
                let (cw, chh) = measure_node(ch, surface, skin, tokens, ctx, rs, dwrite, cache);
                sum_w += cw;
                max_h = max_h.max(chh);
                count += 1;
            }
            if count > 1 {
                sum_w += gap * (count - 1) as f32;
            }
            (sum_w + p[1] + p[3], max_h + p[0] + p[2])
        }
        NodeType::Column => {
            let mut max_w = 0.0f32;
            let mut sum_h = 0.0f32;
            let mut count = 0usize;
            for ch in &node.children {
                if ch.layout.position == PositionMode::Absolute || !is_visible(ch, ctx, tokens) {
                    continue;
                }
                let (cw, chh) = measure_node(ch, surface, skin, tokens, ctx, rs, dwrite, cache);
                max_w = max_w.max(cw);
                sum_h += chh;
                count += 1;
            }
            if count > 1 {
                sum_h += gap * (count - 1) as f32;
            }
            (max_w + p[1] + p[3], sum_h + p[0] + p[2])
        }
        NodeType::Text | NodeType::Badge => {
            let txt = eval_template(node.props.text.as_deref().unwrap_or(""), ctx, tokens);
            let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, &txt, 13.0, 500);
            (tw + p[1] + p[3], th + p[0] + p[2])
        }
        NodeType::Clock => {
            let txt = format_now_clock(node.props.format.as_deref().unwrap_or("HH:mm"));
            let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, &txt, 12.0, 600);
            (tw + p[1] + p[3], th + p[0] + p[2])
        }
        NodeType::Stat => {
            let val = match node.props.stat_key.as_deref() {
                Some("wpm") => rs.wpm as u64,
                _ => rs.today_chars,
            };
            let tpl = node.props.text.as_deref().unwrap_or("{{value}}");
            let txt = tpl.replace("{{value}}", &val.to_string());
            let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, &txt, 12.0, 600);
            (tw + p[1] + p[3], th + p[0] + p[2])
        }
        NodeType::SchemeBadge => {
            let lbl = scheme_display_name(&rs.view.active_scheme);
            if lbl.is_empty() {
                (0.0, 0.0)
            } else {
                let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, lbl, 11.0, 700);
                (tw + p[1] + p[3], th.max(22.0))
            }
        }
        NodeType::SingleCharBadge => {
            if !rs.view.single_char_only {
                (0.0, 0.0)
            } else {
                let lbl = node.props.text.as_deref().unwrap_or("单字");
                let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, lbl, 11.0, 700);
                ((tw + p[1] + p[3]).max(40.0), th.max(22.0))
            }
        }
        NodeType::CommittedPrefix => {
            if rs.view.committed_prefix.is_empty() {
                (0.0, 0.0)
            } else {
                let (tw, th) = measure_styled_text(
                    dwrite, cache, &node.font, tokens, &rs.view.committed_prefix, 14.5, 600,
                );
                (tw + 6.0, th.max(24.0))
            }
        }
        NodeType::Preedit => {
            let (tw, th) = measure_styled_text(
                dwrite, cache, &node.font, tokens, &rs.view.raw_display, 14.5, 600,
            );
            (tw + 8.0, th.max(24.0))
        }
        NodeType::SegmentBar => {
            let preview = rs
                .view
                .candidates
                .get(rs.view.selected_in_page)
                .filter(|c| !c.segments.is_empty())
                .or_else(|| rs.view.candidates.first());
            let mut sum_w = 0.0f32;
            let mut max_h = 24.0f32;
            if let Some(c) = preview {
                for (i, seg) in c.segments.iter().enumerate() {
                    let (sw, sh) =
                        measure_styled_text(dwrite, cache, &node.font, tokens, &seg.text, 14.5, 600);
                    sum_w += sw + 4.0;
                    if i + 1 < c.segments.len() {
                        sum_w += gap;
                    }
                    max_h = max_h.max(sh);
                }
            }
            (sum_w, max_h)
        }
        NodeType::AiSuggestion => {
            let Some(ai) = rs.view.ai_suggestion.as_deref().filter(|s| !s.is_empty()) else {
                return (0.0, 0.0);
            };
            let tpl = node.props.text.as_deref().unwrap_or("Tab ✦ {{state.ai_suggestion}}");
            let txt = eval_template(tpl, ctx, tokens).replace("{{state.ai_suggestion}}", ai);
            let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, &txt, 11.0, 700);
            (tw + p[1] + p[3], th.max(22.0))
        }
        NodeType::PageControls => {
            if rs.view.total_pages <= 1 {
                (0.0, 0.0)
            } else {
                (node.layout.width.unwrap_or(74.0), node.layout.height.unwrap_or(22.0))
            }
        }
        NodeType::CandidateList | NodeType::CandidateItem => {
            let is_vertical = node.layout.direction.as_deref() == Some("vertical");
            let show_idx = node.props.show_index.unwrap_or(true);
            let idx_w = if show_idx { node.props.index_width.unwrap_or(22.0) } else { 0.0 };
            let item_h = node.layout.height.unwrap_or(34.0);
            if rs.view.expanded && !rs.view.expanded_rows.is_empty() {
                let row_pad_x = 6.0f32;
                let row_pad_y = 2.0f32;
                let row_gap = 4.0f32;
                let mut total_w = 0.0f32;
                let mut total_h = 0.0f32;
                if is_vertical {
                    for (r_idx, row) in rs.view.expanded_rows.iter().enumerate() {
                        let mut col_w = 0.0f32;
                        let mut col_h = row_pad_y * 2.0;
                        for (i, c) in row.iter().enumerate() {
                            let (tw, _) = measure_styled_text(
                                dwrite, cache, &node.font, tokens, c.display_str(), 16.0, 500,
                            );
                            col_w = col_w.max(idx_w + tw + 18.0);
                            col_h += item_h;
                            if i + 1 < row.len() {
                                col_h += gap;
                            }
                        }
                        total_w += col_w + row_pad_x * 2.0;
                        if r_idx + 1 < rs.view.expanded_rows.len() {
                            total_w += row_gap;
                        }
                        total_h = total_h.max(col_h);
                    }
                } else {
                    let row_h = item_h + row_pad_y * 2.0;
                    for (r_idx, row) in rs.view.expanded_rows.iter().enumerate() {
                        let mut row_w = row_pad_x * 2.0 + 2.0;
                        for (i, c) in row.iter().enumerate() {
                            let (tw, _) = measure_styled_text(
                                dwrite, cache, &node.font, tokens, c.display_str(), 16.0, 500,
                            );
                            row_w += idx_w + tw + 18.0;
                            if i + 1 < row.len() {
                                row_w += gap;
                            }
                        }
                        total_w = total_w.max(row_w);
                        total_h += row_h;
                        if r_idx + 1 < rs.view.expanded_rows.len() {
                            total_h += row_gap;
                        }
                    }
                }
                (total_w.max(0.0), total_h.max(item_h))
            } else {
                let mut total_w = 0.0f32;
                let mut total_h = 0.0f32;
                for (i, c) in rs.view.candidates.iter().enumerate() {
                    let (tw, _) = measure_styled_text(
                        dwrite, cache, &node.font, tokens, c.display_str(), 16.0, 500,
                    );
                    let iw = idx_w + tw + 18.0;
                    if is_vertical {
                        total_w = total_w.max(iw);
                        total_h += item_h;
                        if i + 1 < rs.view.candidates.len() {
                            total_h += gap;
                        }
                    } else {
                        total_w += iw;
                        if i + 1 < rs.view.candidates.len() {
                            total_w += gap;
                        }
                        total_h = item_h;
                    }
                }
                if rs.view.candidates.is_empty() {
                    (0.0, 0.0)
                } else {
                    (total_w.max(0.0), total_h.max(item_h))
                }
            }
        }
        NodeType::KbHeader | NodeType::KbCandidateStrip | NodeType::KbCanvas | NodeType::KbActionBar => {
            (node.layout.width.unwrap_or(440.0), node.layout.height.unwrap_or(36.0))
        }
        NodeType::StatusToggle | NodeType::Button => {
            let lbl = node
                .props
                .text
                .as_deref()
                .or(node.props.label_on.as_deref())
                .unwrap_or("●");
            let (tw, th) = measure_styled_text(dwrite, cache, &node.font, tokens, lbl, 12.5, 600);
            ((tw + p[1] + p[3]).max(26.0), (th + p[0] + p[2]).max(26.0))
        }
        NodeType::WidgetRef => {
            if let Some(wid) = &node.props.widget_id {
                if let Some(w_node) = skin.widgets.get(wid) {
                    return measure_node(w_node, surface, skin, tokens, ctx, rs, dwrite, cache);
                }
            }
            (0.0, 0.0)
        }
    };

    let mut w = node.layout.width.unwrap_or(iw);
    // For CandidateList / CandidateItem, `layout.height` specifies the per-item height,
    // NOT the total container height (especially critical in vertical candidate mode).
    let mut h = if matches!(node.node_type, NodeType::CandidateList | NodeType::CandidateItem) {
        ih
    } else {
        node.layout.height.unwrap_or(ih)
    };
    if let Some(mw) = node.layout.min_width {
        w = w.max(mw);
    }
    if let Some(mh) = node.layout.min_height {
        h = h.max(mh);
    }
    if let Some(xw) = node.layout.max_width {
        w = w.min(xw);
    }
    if let Some(xh) = node.layout.max_height {
        h = h.min(xh);
    }
    (w + m[1] + m[3], h + m[0] + m[2])
}

fn measure_styled_text(
    dwrite: &IDWriteFactory,
    cache: &mut MediaCache,
    font: &FontStyle,
    tokens: &SkinTokens,
    text: &str,
    default_size: f32,
    default_weight: u32,
) -> (f32, f32) {
    if text.is_empty() {
        return (0.0, default_size + 6.0);
    }
    if let Some(fmt) = cache.get_text_format(dwrite, font, tokens, default_size, default_weight, "left") {
        return measure_text_with_emoji(dwrite, &fmt, text);
    }
    (text.chars().count() as f32 * default_size * 0.9, default_size + 8.0)
}

#[derive(Clone, Copy)]
struct AnimTransform {
    opacity: f32,
    rotate_deg: f32,
    scale: f32,
    dx: f32,
    dy: f32,
}

fn eval_node_transform(node: &SkinNode, time_ms: u64) -> AnimTransform {
    let mut t = AnimTransform {
        opacity: node.style.opacity.unwrap_or(1.0),
        rotate_deg: node.layout.rotate.unwrap_or(0.0),
        scale: node.layout.scale.unwrap_or(1.0),
        dx: 0.0,
        dy: 0.0,
    };
    for anim in &node.animations {
        let v = eval_animation(anim, time_ms);
        match anim.prop.as_str() {
            "opacity" => t.opacity *= v.clamp(0.0, 1.0),
            "rotate" => t.rotate_deg += v,
            "scale" | "pulse" => t.scale *= v.max(0.01),
            "offset_x" => t.dx += v,
            "offset_y" => t.dy += v,
            _ => {}
        }
    }
    t
}

/// Compute layout size & out-of-bounds window margin for a surface before Direct2D rendering.
pub fn measure_surface(
    skin: &SkinPackage,
    surface_name: &str,
    rs: &RenderState<'_>,
    dwrite: &IDWriteFactory,
    cache: &mut MediaCache,
) -> SurfaceFrameInfo {
    let tokens = skin.resolved_tokens(rs.is_dark);
    let ctx = build_skin_context(rs);
    let surface = skin.surfaces.get(surface_name).cloned().unwrap_or_default();
    let pad_win = surface.window_padding.max(4.0);

    let (mut card_w, mut card_h) = if let Some(root) = &surface.root {
        measure_node(root, &surface, skin, &tokens, &ctx, rs, dwrite, cache)
    } else {
        (220.0, 64.0)
    };
    if let Some(w) = surface.width {
        card_w = w;
    }
    if let Some(h) = surface.height {
        card_h = h;
    }
    if let Some(mw) = surface.min_width {
        card_w = card_w.max(mw);
    }
    if let Some(mh) = surface.min_height {
        card_h = card_h.max(mh);
    }

    // Reserve extra space if any absolute decoration hangs outside the main card!
    let (mut ex_l, mut ex_t, mut ex_r, mut ex_b) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    if let Some(root) = &surface.root {
        collect_overflow(root, card_w, card_h, &mut ex_l, &mut ex_t, &mut ex_r, &mut ex_b);
    }

    let left_pad = pad_win + ex_l;
    let top_pad = pad_win + ex_t;
    let right_pad = pad_win + ex_r;
    let bottom_pad = pad_win + ex_b;

    SurfaceFrameInfo {
        win_w_dip: card_w + left_pad + right_pad,
        win_h_dip: card_h + top_pad + bottom_pad,
        card_origin_x: left_pad,
        card_origin_y: top_pad,
        card_w,
        card_h,
        hits: Vec::new(),
        kb_canvas_rect: None,
    }
}

fn collect_overflow(
    node: &SkinNode,
    parent_w: f32,
    parent_h: f32,
    ex_l: &mut f32,
    ex_t: &mut f32,
    ex_r: &mut f32,
    ex_b: &mut f32,
) {
    for ch in &node.children {
        if ch.layout.position == PositionMode::Absolute {
            let cw = ch.layout.width.unwrap_or(0.0);
            let chh = ch.layout.height.unwrap_or(0.0);
            let r = place_absolute_rect(
                D2D_RECT_F { left: 0.0, top: 0.0, right: parent_w, bottom: parent_h },
                ch.layout.anchor.as_deref().unwrap_or("top_left"),
                ch.layout.x.unwrap_or(0.0),
                ch.layout.y.unwrap_or(0.0),
                cw,
                chh,
            );
            if r.left < 0.0 {
                *ex_l = ex_l.max(-r.left);
            }
            if r.top < 0.0 {
                *ex_t = ex_t.max(-r.top);
            }
            if r.right > parent_w {
                *ex_r = ex_r.max(r.right - parent_w);
            }
            if r.bottom > parent_h {
                *ex_b = ex_b.max(r.bottom - parent_h);
            }
        }
    }
}

fn place_absolute_rect(
    parent: D2D_RECT_F,
    anchor: &str,
    ox: f32,
    oy: f32,
    w: f32,
    h: f32,
) -> D2D_RECT_F {
    let pw = parent.right - parent.left;
    let ph = parent.bottom - parent.top;
    let left = match anchor {
        "top_center" | "center" | "bottom_center" => parent.left + (pw - w) * 0.5 + ox,
        "top_right" | "center_right" | "bottom_right" => parent.right - w + ox,
        _ => parent.left + ox,
    };
    let top = match anchor {
        "center_left" | "center" | "center_right" => parent.top + (ph - h) * 0.5 + oy,
        "bottom_left" | "bottom_center" | "bottom_right" => parent.bottom - h + oy,
        _ => parent.top + oy,
    };
    D2D_RECT_F {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// Render an entire JSON-driven surface into `dc`, returning interactive hit regions.
pub fn draw_surface(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    skin: &SkinPackage,
    surface_name: &str,
    frame: &mut SurfaceFrameInfo,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
) {
    let tokens = skin.resolved_tokens(rs.is_dark);
    let ctx = build_skin_context(rs);
    let surface = skin.surfaces.get(surface_name).cloned().unwrap_or_default();
    let Some(root) = &surface.root else {
        return;
    };
    let root_rect = D2D_RECT_F {
        left: frame.card_origin_x,
        top: frame.card_origin_y,
        right: frame.card_origin_x + frame.card_w,
        bottom: frame.card_origin_y + frame.card_h,
    };
    draw_node(
        dc, dwrite, root, root_rect, &surface, skin, &tokens, &ctx, rs, cache, frame,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_node(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    node: &SkinNode,
    rect: D2D_RECT_F,
    surface: &SurfaceDef,
    skin: &SkinPackage,
    tokens: &SkinTokens,
    ctx: &SkinContext,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
    frame: &mut SurfaceFrameInfo,
) {
    if !is_visible(node, ctx, tokens) {
        return;
    }
    let w = (rect.right - rect.left).max(0.0);
    let h = (rect.bottom - rect.top).max(0.0);
    if w <= 0.1 || h <= 0.1 {
        return;
    }

    let anim = eval_node_transform(node, rs.time_ms);
    let need_xform = anim.rotate_deg.abs() > 0.01 || (anim.scale - 1.0).abs() > 0.005 || anim.dx.abs() > 0.01 || anim.dy.abs() > 0.01;
    let mut prev_xform = Matrix3x2::identity();
    if need_xform {
        unsafe {
            dc.GetTransform(&mut prev_xform);
            let center = Vector2 {
                X: (rect.left + rect.right) * 0.5,
                Y: (rect.top + rect.bottom) * 0.5,
            };
            // NOTE: `D2D1MakeRotateMatrix` (wrapped by `Matrix3x2::rotation_around`) takes DEGREES, not radians!
            let m = Matrix3x2::scale_around(anim.scale, anim.scale, center)
                * Matrix3x2::rotation_around(anim.rotate_deg, center)
                * Matrix3x2::translation(anim.dx, anim.dy)
                * prev_xform;
            dc.SetTransform(&m);
        }
    }

    // Hover state resolution for interactive buttons/toggles
    let is_hover = node
        .props
        .action
        .as_deref()
        .map(|a| rs.hover_action == Some(a))
        .unwrap_or(false);
    let hover_ovr = if is_hover { node.states.get("hover") } else { None };
    let effective_style = merge_style(&node.style, hover_ovr);
    let radius = effective_style.radius.map(|r| r.max_radius()).unwrap_or(0.0);
    let opacity = anim.opacity.clamp(0.0, 1.0);

    // Draw shadows, background & border
    if !effective_style.shadows.is_empty() {
        draw_shadows(dc, &rect, radius, &effective_style.shadows, tokens);
    }
    if let Some(bg) = &effective_style.background {
        match bg {
            BackgroundDef::Image(bg_img) => {
                if let Some(dir) = rs.skin_dir {
                    let full = dir.join(&bg_img.image);
                    if let Some(media) = cache.get_or_decode_image(&full) {
                        let f = media.frame_at(rs.time_ms);
                        let img_op = (bg_img.opacity.unwrap_or(1.0) * opacity).clamp(0.0, 1.0);
                        if bg_img.fit.as_deref() == Some("nine_slice") {
                            draw_nine_slice_frame(
                                dc,
                                f,
                                &rect,
                                bg_img.slice.unwrap_or([16.0, 16.0, 16.0, 16.0]),
                                img_op,
                            );
                        } else {
                            draw_frame_in_rect(dc, f, &rect, bg_img.fit.as_deref(), img_op);
                        }
                    }
                }
            }
            _ => {
                if let Some(brush) = create_bg_brush(dc, &rect, bg, tokens, opacity) {
                    unsafe {
                        let rr = D2D1_ROUNDED_RECT {
                            rect,
                            radiusX: radius,
                            radiusY: radius,
                        };
                        dc.FillRoundedRectangle(&rr, &brush);
                    }
                }
            }
        }
    }
    if let Some(border) = &effective_style.border {
        draw_border(dc, &rect, effective_style.radius, border, tokens, opacity);
    }

    if node.layout.drag_window && node.layout.pointer_events.as_deref() != Some("none") {
        frame.hits.push(HitRegion {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
            kind: HitKind::DragWindow,
        });
    }

    let p = pad(node);
    let inner = D2D_RECT_F {
        left: rect.left + p[3],
        top: rect.top + p[0],
        right: (rect.right - p[1]).max(rect.left + p[3]),
        bottom: (rect.bottom - p[2]).max(rect.top + p[0]),
    };

    match node.node_type {
        NodeType::Row => {
            draw_flex_children(
                dc, dwrite, node, inner, true, surface, skin, tokens, ctx, rs, cache, frame,
            );
        }
        NodeType::Column => {
            draw_flex_children(
                dc, dwrite, node, inner, false, surface, skin, tokens, ctx, rs, cache, frame,
            );
        }
        NodeType::Box | NodeType::Stack => {
            for ch in &node.children {
                if ch.layout.position == PositionMode::Absolute {
                    continue;
                }
                draw_node(dc, dwrite, ch, inner, surface, skin, tokens, ctx, rs, cache, frame);
            }
        }
        NodeType::Divider => {
            // Already painted via background above
        }
        NodeType::Shape => {
            if node.props.shape.as_deref() == Some("ellipse") {
                if let Some(bg) = &effective_style.background {
                    if let Some(brush) = create_bg_brush(dc, &rect, bg, tokens, opacity) {
                        unsafe {
                            let el = D2D1_ELLIPSE {
                                point: Vector2 {
                                    X: (rect.left + rect.right) * 0.5,
                                    Y: (rect.top + rect.bottom) * 0.5,
                                },
                                radiusX: w * 0.5,
                                radiusY: h * 0.5,
                            };
                            dc.FillEllipse(&el, &brush);
                        }
                    }
                }
            }
        }
        NodeType::Text | NodeType::Badge => {
            let txt = eval_template(node.props.text.as_deref().unwrap_or(""), ctx, tokens);
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &txt, &inner, 13.0, 500, "left", opacity,
            );
        }
        NodeType::Clock => {
            let txt = format_now_clock(node.props.format.as_deref().unwrap_or("HH:mm"));
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &txt, &inner, 12.0, 600, "center", opacity,
            );
        }
        NodeType::Stat => {
            let val = match node.props.stat_key.as_deref() {
                Some("wpm") => rs.wpm as u64,
                _ => rs.today_chars,
            };
            let tpl = node.props.text.as_deref().unwrap_or("{{value}}");
            let txt = tpl.replace("{{value}}", &val.to_string());
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &txt, &inner, 12.0, 600, "center", opacity,
            );
        }
        NodeType::Image | NodeType::AnimatedImage => {
            if let Some(src) = node.props.src.as_deref().filter(|s| !s.is_empty()) {
                if let Some(dir) = rs.skin_dir {
                    let full = dir.join(src);
                    if let Some(media) = cache.get_or_decode_image(&full) {
                        let f = media.frame_at(rs.time_ms);
                        if node.props.fit.as_deref() == Some("nine_slice") {
                            draw_nine_slice_frame(
                                dc,
                                f,
                                &inner,
                                node.props.slice.unwrap_or([16.0, 16.0, 16.0, 16.0]),
                                opacity,
                            );
                        } else {
                            draw_frame_in_rect(dc, f, &inner, node.props.fit.as_deref(), opacity);
                        }
                    }
                }
            }
        }
        NodeType::Svg => {
            let raw_svg = if let Some(inline) = node.props.svg.as_deref().filter(|s| !s.is_empty()) {
                Some(inline.to_string())
            } else if let (Some(src), Some(dir)) = (node.props.src.as_deref().filter(|s| !s.is_empty()), rs.skin_dir) {
                cache.load_svg_file(&dir.join(src))
            } else {
                None
            };
            if let Some(svg_src) = raw_svg {
                let resolved_svg = render_svg_template(&svg_src, &node.props.svg_vars, ctx, tokens);
                let tw = ((inner.right - inner.left) * 2.0).ceil() as u32;
                let th = ((inner.bottom - inner.top) * 2.0).ceil() as u32;
                if let Some(f) = cache.rasterize_svg(&resolved_svg, tw.max(16), th.max(16)) {
                    draw_frame_in_rect(dc, f, &inner, node.props.fit.as_deref(), opacity);
                }
            }
        }
        NodeType::SchemeBadge => {
            let lbl = scheme_display_name(&rs.view.active_scheme);
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, lbl, &inner, 11.0, 700, "center", opacity,
            );
        }
        NodeType::SingleCharBadge => {
            let lbl = node.props.text.as_deref().unwrap_or("单字");
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, lbl, &inner, 11.0, 700, "center", opacity,
            );
        }
        NodeType::CommittedPrefix => {
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &rs.view.committed_prefix, &inner, 14.5, 600, "left", opacity,
            );
        }
        NodeType::Preedit => {
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &rs.view.raw_display, &inner, 14.5, 600, "left", opacity,
            );
        }
        NodeType::SegmentBar => {
            let preview = rs
                .view
                .candidates
                .get(rs.view.selected_in_page)
                .filter(|c| !c.segments.is_empty())
                .or_else(|| rs.view.candidates.first());
            if let Some(c) = preview {
                let mut sx = inner.left;
                let uh = node.props.underline_height.unwrap_or(1.8);
                let gap = node.layout.gap.unwrap_or(4.0);
                for seg in &c.segments {
                    let (sw, _) = measure_styled_text(dwrite, cache, &node.font, tokens, &seg.text, 14.5, 600);
                    let col_hex = channel_hex(seg.channel, surface);
                    let mut col = resolve_d2d_color(col_hex, tokens, [0.39, 0.4, 0.95, 1.0]);
                    col.a *= opacity;
                    unsafe {
                        if let Ok(br) = dc.CreateSolidColorBrush(&col, None) {
                            if let Some(fmt) = cache.get_text_format(dwrite, &node.font, tokens, 14.5, 600, "left") {
                                let srect = D2D_RECT_F {
                                    left: sx,
                                    top: inner.top,
                                    right: sx + sw + 4.0,
                                    bottom: inner.bottom - 2.0,
                                };
                                draw_text_in_rect(
                                    dc, dwrite, &fmt, &seg.text, &srect, &br.clone().into(), true,
                                );
                            }
                            dc.DrawLine(
                                Vector2 { X: sx, Y: inner.bottom - 1.5 },
                                Vector2 { X: sx + sw, Y: inner.bottom - 1.5 },
                                &br,
                                uh,
                                None,
                            );
                        }
                    }
                    sx += sw + 4.0 + gap;
                }
            }
        }
        NodeType::AiSuggestion => {
            if let Some(ai) = rs.view.ai_suggestion.as_deref().filter(|s| !s.is_empty()) {
                let tpl = node.props.text.as_deref().unwrap_or("Tab ✦ {{state.ai_suggestion}}");
                let txt = eval_template(tpl, ctx, tokens).replace("{{state.ai_suggestion}}", ai);
                draw_styled_text(
                    dc, dwrite, cache, &node.font, tokens, &txt, &inner, 11.0, 700, "center", opacity,
                );
                frame.hits.push(HitRegion {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                    kind: HitKind::AiSuggestion,
                });
            }
        }
        NodeType::PageControls => {
            if rs.view.total_pages > 1 {
                let show_text = node.props.show_page_text.unwrap_or(true);
                let btn_w = if show_text { 18.0 } else { ((rect.right - rect.left) * 0.5).max(14.0) };
                let prev_r = D2D_RECT_F {
                    left: rect.left,
                    top: rect.top,
                    right: rect.left + btn_w,
                    bottom: rect.bottom,
                };
                let next_r = D2D_RECT_F {
                    left: rect.right - btn_w,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                };
                let has_prev = rs.view.page > 0;
                let has_next = rs.view.page + 1 < rs.view.total_pages;
                let prev_img = if !has_prev {
                    node.props.prev_disabled_src.as_deref().or(node.props.prev_src.as_deref())
                } else {
                    node.props.prev_src.as_deref()
                };
                let next_img = if !has_next {
                    node.props.next_disabled_src.as_deref().or(node.props.next_src.as_deref())
                } else {
                    node.props.next_src.as_deref()
                };
                let mut drew_prev = false;
                if let (Some(src), Some(dir)) = (prev_img, rs.skin_dir) {
                    if let Some(m) = cache.get_or_decode_image(&dir.join(src)) {
                        draw_frame_in_rect(dc, m.frame_at(rs.time_ms), &prev_r, Some("contain"), opacity);
                        drew_prev = true;
                    }
                }
                if !drew_prev {
                    draw_styled_text(dc, dwrite, cache, &node.font, tokens, "‹", &prev_r, 12.0, 400, "center", opacity);
                }
                if show_text {
                    let mid_r = D2D_RECT_F {
                        left: prev_r.right,
                        top: rect.top,
                        right: next_r.left,
                        bottom: rect.bottom,
                    };
                    let pg = format!("{}/{}", rs.view.page + 1, rs.view.total_pages);
                    draw_styled_text(dc, dwrite, cache, &node.font, tokens, &pg, &mid_r, 12.0, 400, "center", opacity);
                }
                let mut drew_next = false;
                if let (Some(src), Some(dir)) = (next_img, rs.skin_dir) {
                    if let Some(m) = cache.get_or_decode_image(&dir.join(src)) {
                        draw_frame_in_rect(dc, m.frame_at(rs.time_ms), &next_r, Some("contain"), opacity);
                        drew_next = true;
                    }
                }
                if !drew_next {
                    draw_styled_text(dc, dwrite, cache, &node.font, tokens, "›", &next_r, 12.0, 400, "center", opacity);
                }
                frame.hits.push(HitRegion {
                    left: prev_r.left, top: prev_r.top, right: prev_r.right, bottom: prev_r.bottom,
                    kind: HitKind::PrevPage,
                });
                frame.hits.push(HitRegion {
                    left: next_r.left, top: next_r.top, right: next_r.right, bottom: next_r.bottom,
                    kind: HitKind::NextPage,
                });
            }
        }
        NodeType::CandidateList | NodeType::CandidateItem => {
            draw_candidate_list(dc, dwrite, node, inner, tokens, rs, cache, frame, opacity);
        }
        NodeType::KbHeader => {
            let title = format!("ZIME 软键盘 · {}", scheme_display_name(&rs.view.active_scheme));
            draw_styled_text(
                dc, dwrite, cache, &node.font, tokens, &title,
                &D2D_RECT_F { left: inner.left + 6.0, top: inner.top, right: inner.right - 120.0, bottom: inner.bottom },
                12.5, 600, "left", opacity,
            );
            let layout_r = D2D_RECT_F {
                left: inner.right - 114.0, top: inner.top + 3.0, right: inner.right - 40.0, bottom: inner.bottom - 3.0,
            };
            let close_r = D2D_RECT_F {
                left: inner.right - 34.0, top: inner.top + 3.0, right: inner.right - 6.0, bottom: inner.bottom - 3.0,
            };
            let pill_bg = resolve_d2d_color("$colors.kb_func_bg", tokens, [0.9, 0.92, 0.96, 0.9]);
            unsafe {
                if let Ok(b) = dc.CreateSolidColorBrush(&pill_bg, None) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: layout_r, radiusX: 6.0, radiusY: 6.0 }, &b);
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: close_r, radiusX: 6.0, radiusY: 6.0 }, &b);
                }
            }
            let lbl = if rs.view.active_layout.to_lowercase().contains("mobile") { "移动" } else { "桌面" };
            draw_styled_text(dc, dwrite, cache, &node.font, tokens, lbl, &layout_r, 11.0, 600, "center", opacity);
            draw_styled_text(dc, dwrite, cache, &node.font, tokens, "×", &close_r, 13.0, 600, "center", opacity);
            frame.hits.push(HitRegion {
                left: inner.left, top: inner.top, right: layout_r.left - 4.0, bottom: inner.bottom,
                kind: HitKind::DragWindow,
            });
            frame.hits.push(HitRegion {
                left: layout_r.left, top: layout_r.top, right: layout_r.right, bottom: layout_r.bottom,
                kind: HitKind::Action("kb_toggle_layout".to_string()),
            });
            frame.hits.push(HitRegion {
                left: close_r.left, top: close_r.top, right: close_r.right, bottom: close_r.bottom,
                kind: HitKind::Action("kb_close".to_string()),
            });
        }
        NodeType::KbCandidateStrip => {
            if rs.view.candidates.is_empty() {
                let hint = if rs.view.raw_display.is_empty() {
                    "点击下方键位体验空间容错输入"
                } else {
                    &rs.view.raw_display
                };
                draw_styled_text(dc, dwrite, cache, &node.font, tokens, hint, &inner, 12.0, 400, "center", opacity * 0.7);
            } else {
                let list_area = D2D_RECT_F {
                    left: inner.left + 6.0, top: inner.top + 3.0, right: inner.right - 48.0, bottom: inner.bottom - 3.0,
                };
                let mut cx = list_area.left;
                for (i, c) in rs.view.candidates.iter().enumerate() {
                    let (tw, _) = measure_styled_text(dwrite, cache, &node.font, tokens, c.display_str(), 14.5, 500);
                    let iw = tw + 16.0;
                    if cx + iw > list_area.right {
                        break;
                    }
                    let ir = D2D_RECT_F { left: cx, top: list_area.top, right: cx + iw, bottom: list_area.bottom };
                    let is_sel = i == rs.view.selected_in_page;
                    if is_sel {
                        let bg = resolve_d2d_color("$colors.accent_pill", tokens, [0.31, 0.27, 0.9, 0.94]);
                        unsafe {
                            if let Ok(b) = dc.CreateSolidColorBrush(&bg, None) {
                                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: ir, radiusX: 7.0, radiusY: 7.0 }, &b);
                            }
                        }
                    }
                    let mut fnt = node.font.clone();
                    if is_sel {
                        fnt.color = Some("$colors.accent_pill_text".to_string());
                    }
                    draw_styled_text(dc, dwrite, cache, &fnt, tokens, c.display_str(), &ir, 14.5, 500, "center", opacity);
                    frame.hits.push(HitRegion {
                        left: ir.left, top: ir.top, right: ir.right, bottom: ir.bottom,
                        kind: HitKind::Candidate(i),
                    });
                    cx += iw + 4.0;
                }
                if rs.view.total_pages > 1 {
                    let prev_r = D2D_RECT_F { left: inner.right - 42.0, top: inner.top + 6.0, right: inner.right - 22.0, bottom: inner.bottom - 6.0 };
                    let next_r = D2D_RECT_F { left: inner.right - 21.0, top: inner.top + 6.0, right: inner.right - 3.0, bottom: inner.bottom - 6.0 };
                    draw_styled_text(dc, dwrite, cache, &node.font, tokens, "‹", &prev_r, 13.0, 600, "center", opacity);
                    draw_styled_text(dc, dwrite, cache, &node.font, tokens, "›", &next_r, 13.0, 600, "center", opacity);
                    frame.hits.push(HitRegion { left: prev_r.left, top: prev_r.top, right: prev_r.right, bottom: prev_r.bottom, kind: HitKind::PrevPage });
                    frame.hits.push(HitRegion { left: next_r.left, top: next_r.top, right: next_r.right, bottom: next_r.bottom, kind: HitKind::NextPage });
                }
            }
        }
        NodeType::KbCanvas => {
            frame.kb_canvas_rect = Some(inner);
            frame.hits.push(HitRegion {
                left: inner.left, top: inner.top, right: inner.right, bottom: inner.bottom,
                kind: HitKind::KbCanvas,
            });
            draw_kb_canvas(dc, dwrite, surface, tokens, rs, cache, &inner, opacity);
        }
        NodeType::KbActionBar => {
            let btns = [
                ("清空", "kb_clear", 0.16f32, false),
                ("空格 / 上屏", "kb_space", 0.44, false),
                ("退格", "kb_backspace", 0.18, false),
                ("回车", "kb_enter", 0.22, true),
            ];
            let gap = node.layout.gap.unwrap_or(6.0);
            let avail_w = (inner.right - inner.left) - gap * (btns.len() - 1) as f32;
            let mut bx = inner.left;
            for (lbl, act, frac, primary) in btns {
                let bw = avail_w * frac;
                let br = D2D_RECT_F { left: bx, top: inner.top, right: bx + bw, bottom: inner.bottom };
                let is_hov = rs.hover_action == Some(act);
                let col_key = if primary {
                    "$colors.accent_pill"
                } else if is_hov {
                    "$colors.kb_hover_bg"
                } else {
                    "$colors.kb_func_bg"
                };
                let bg = resolve_d2d_color(col_key, tokens, [0.3, 0.35, 0.45, 0.9]);
                unsafe {
                    if let Ok(b) = dc.CreateSolidColorBrush(&bg, None) {
                        dc.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: br, radiusX: radius.max(7.0), radiusY: radius.max(7.0) },
                            &b,
                        );
                    }
                }
                let mut fnt = node.font.clone();
                if primary {
                    fnt.color = Some("$colors.accent_pill_text".to_string());
                }
                draw_styled_text(dc, dwrite, cache, &fnt, tokens, lbl, &br, 13.0, 600, "center", opacity);
                frame.hits.push(HitRegion {
                    left: br.left, top: br.top, right: br.right, bottom: br.bottom,
                    kind: HitKind::Action(act.to_string()),
                });
                bx += bw + gap;
            }
        }
        NodeType::StatusToggle => {
            let act = node.props.action.as_deref().unwrap_or("");
            let is_on = match act {
                "toggle_input_mode" => !rs.view.passthrough,
                "toggle_punctuation" => rs.punctuation_mode == PunctuationMode::Chinese,
                "toggle_script" => rs.script_mode == ScriptMode::Traditional,
                "toggle_single_char" => rs.view.single_char_only,
                _ => true,
            };
            let is_hov = !act.is_empty() && rs.hover_action == Some(act);
            let img_src = if is_on {
                if is_hov { node.props.src_on_hover.as_deref() } else { None }
                    .or(node.props.src_on.as_deref())
            } else {
                if is_hov { node.props.src_off_hover.as_deref() } else { None }
                    .or(node.props.src_off.as_deref())
            };
            let mut drew_img = false;
            if let (Some(src), Some(dir)) = (img_src, rs.skin_dir) {
                if let Some(m) = cache.get_or_decode_image(&dir.join(src)) {
                    draw_frame_in_rect(dc, m.frame_at(rs.time_ms), &inner, node.props.fit.as_deref().or(Some("contain")), opacity);
                    drew_img = true;
                }
            }
            if !drew_img {
                let lbl = if is_on {
                    node.props.label_on.as_deref().or(node.props.text.as_deref()).unwrap_or("ON")
                } else {
                    node.props.label_off.as_deref().or(node.props.text.as_deref()).unwrap_or("OFF")
                };
                draw_styled_text(dc, dwrite, cache, &node.font, tokens, lbl, &inner, 12.5, 700, "center", opacity);
            }
            if !act.is_empty() {
                frame.hits.push(HitRegion {
                    left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom,
                    kind: HitKind::Action(act.to_string()),
                });
            }
        }
        NodeType::Button => {
            let mut drew_img = false;
            if let (Some(src), Some(dir)) = (node.props.src.as_deref().filter(|s| !s.is_empty()), rs.skin_dir) {
                if let Some(m) = cache.get_or_decode_image(&dir.join(src)) {
                    draw_frame_in_rect(dc, m.frame_at(rs.time_ms), &inner, node.props.fit.as_deref().or(Some("contain")), opacity);
                    drew_img = true;
                }
            }
            if !drew_img {
                let txt = eval_template(node.props.text.as_deref().unwrap_or(""), ctx, tokens);
                draw_styled_text(dc, dwrite, cache, &node.font, tokens, &txt, &inner, 13.0, 500, "center", opacity);
            }
            if let Some(act) = node.props.action.as_deref().filter(|s| !s.is_empty()) {
                frame.hits.push(HitRegion {
                    left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom,
                    kind: HitKind::Action(act.to_string()),
                });
            }
        }
        NodeType::WidgetRef => {
            if let Some(wid) = &node.props.widget_id {
                if let Some(w_node) = skin.widgets.get(wid) {
                    draw_node(dc, dwrite, w_node, inner, surface, skin, tokens, ctx, rs, cache, frame);
                }
            }
        }
    }

    // Draw absolute-positioned children on top (supporting out-of-bounds stickers/SVGs!)
    let mut abs_children: Vec<&SkinNode> = node
        .children
        .iter()
        .filter(|c| c.layout.position == PositionMode::Absolute)
        .collect();
    abs_children.sort_by_key(|c| c.layout.z_index);
    for ch in abs_children {
        let (cw, chh) = measure_node(ch, surface, skin, tokens, ctx, rs, dwrite, cache);
        let cr = place_absolute_rect(
            rect,
            ch.layout.anchor.as_deref().unwrap_or("top_left"),
            ch.layout.x.unwrap_or(0.0),
            ch.layout.y.unwrap_or(0.0),
            ch.layout.width.unwrap_or(cw),
            ch.layout.height.unwrap_or(chh),
        );
        draw_node(dc, dwrite, ch, cr, surface, skin, tokens, ctx, rs, cache, frame);
    }

    if need_xform {
        unsafe {
            dc.SetTransform(&prev_xform);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_flex_children(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    node: &SkinNode,
    inner: D2D_RECT_F,
    horizontal: bool,
    surface: &SurfaceDef,
    skin: &SkinPackage,
    tokens: &SkinTokens,
    ctx: &SkinContext,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
    frame: &mut SurfaceFrameInfo,
) {
    let gap = node.layout.gap.unwrap_or(0.0);
    let flow_kids: Vec<&SkinNode> = node
        .children
        .iter()
        .filter(|c| c.layout.position != PositionMode::Absolute && is_visible(c, ctx, tokens))
        .collect();
    if flow_kids.is_empty() {
        return;
    }

    let mut sizes = Vec::with_capacity(flow_kids.len());
    let mut total_fixed = 0.0f32;
    let mut total_flex = 0.0f32;
    for ch in &flow_kids {
        let sz = measure_node(ch, surface, skin, tokens, ctx, rs, dwrite, cache);
        sizes.push(sz);
        if let Some(f) = ch.layout.flex.filter(|&v| v > 0.0) {
            total_flex += f;
        } else {
            total_fixed += if horizontal { sz.0 } else { sz.1 };
        }
    }
    let gap_total = if flow_kids.len() > 1 {
        gap * (flow_kids.len() - 1) as f32
    } else {
        0.0
    };
    let avail = if horizontal {
        inner.right - inner.left
    } else {
        inner.bottom - inner.top
    };
    let leftover = (avail - total_fixed - gap_total).max(0.0);
    let cross_align = node.layout.align.as_deref().unwrap_or(if horizontal { "center" } else { "stretch" });

    let mut cursor = if horizontal { inner.left } else { inner.top };
    for (ch, (mw, mh)) in flow_kids.iter().zip(sizes.iter()) {
        let m = margin(ch);
        let flex_span = ch
            .layout
            .flex
            .filter(|&v| v > 0.0)
            .map(|f| leftover * (f / total_flex.max(1e-6)));
        let cr = if horizontal {
            let cw = flex_span.unwrap_or(*mw) - m[1] - m[3];
            let ch_h = match cross_align {
                "stretch" => (inner.bottom - inner.top) - m[0] - m[2],
                _ => *mh - m[0] - m[2],
            };
            let top = match cross_align {
                "center" => inner.top + ((inner.bottom - inner.top) - ch_h) * 0.5,
                "end" => inner.bottom - ch_h - m[2],
                _ => inner.top + m[0],
            };
            let r = D2D_RECT_F {
                left: cursor + m[3],
                top,
                right: cursor + m[3] + cw.max(0.0),
                bottom: top + ch_h.max(0.0),
            };
            cursor += flex_span.unwrap_or(*mw) + gap;
            r
        } else {
            let ch_h = flex_span.unwrap_or(*mh) - m[0] - m[2];
            let cw = match cross_align {
                "stretch" => (inner.right - inner.left) - m[1] - m[3],
                _ => *mw - m[1] - m[3],
            };
            let left = match cross_align {
                "center" => inner.left + ((inner.right - inner.left) - cw) * 0.5,
                "end" => inner.right - cw - m[1],
                _ => inner.left + m[3],
            };
            let r = D2D_RECT_F {
                left,
                top: cursor + m[0],
                right: left + cw.max(0.0),
                bottom: cursor + m[0] + ch_h.max(0.0),
            };
            cursor += flex_span.unwrap_or(*mh) + gap;
            r
        };
        draw_node(dc, dwrite, ch, cr, surface, skin, tokens, ctx, rs, cache, frame);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_candidate_list(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    node: &SkinNode,
    inner: D2D_RECT_F,
    tokens: &SkinTokens,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
    frame: &mut SurfaceFrameInfo,
    opacity: f32,
) {
    let is_vertical = node.layout.direction.as_deref() == Some("vertical");
    let show_idx = node.props.show_index.unwrap_or(true);
    let idx_w = if show_idx { node.props.index_width.unwrap_or(22.0) } else { 0.0 };
    let gap = node.layout.gap.unwrap_or(6.0);
    let item_h = node.layout.height.unwrap_or(34.0);
    let base_rad = node.style.radius.map(|r| r.max_radius()).unwrap_or(8.5);

    if rs.view.expanded && !rs.view.expanded_rows.is_empty() {
        draw_expanded_candidate_list(
            dc, dwrite, node, &inner, tokens, rs, cache, frame, opacity,
            is_vertical, show_idx, idx_w, gap, item_h, base_rad,
        );
        return;
    }

    let mut cx = inner.left;
    let mut cy = inner.top;
    for (i, cand) in rs.view.candidates.iter().enumerate() {
        let (tw, _) = measure_styled_text(dwrite, cache, &node.font, tokens, cand.display_str(), 16.0, 500);
        let iw = if is_vertical {
            (inner.right - inner.left).max(idx_w + tw + 18.0)
        } else {
            idx_w + tw + 18.0
        };
        let rect = D2D_RECT_F {
            left: cx,
            top: cy,
            right: cx + iw,
            bottom: cy + item_h,
        };
        let is_sel = i == rs.view.selected_in_page;
        let is_hov = rs.hover_cand == Some(i);

        let ovr = if is_sel {
            node.states.get("selected")
        } else if is_hov {
            node.states.get("hover")
        } else if cand.action.is_some() {
            node.states.get("action")
        } else {
            None
        };
        let st = merge_style(&node.style, ovr);
        let rad = st.radius.map(|r| r.max_radius()).unwrap_or(base_rad);

        if let Some(bg) = &st.background {
            if let Some(br) = create_bg_brush(dc, &rect, bg, tokens, opacity) {
                unsafe {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: rad, radiusY: rad }, &br);
                }
            }
        }
        if let Some(bd) = &st.border {
            draw_border(dc, &rect, st.radius.or(Some(RadiusDef::Uniform(rad))), bd, tokens, opacity);
        }

        if show_idx {
            let idx_font = FontStyle {
                family: node.font.family.clone(),
                size: Some((node.font.size.unwrap_or(16.0) - 3.5).max(10.0)),
                weight: Some(600),
                align: Some("center".to_string()),
                color: st.color.clone().or_else(|| node.style.color.clone()),
                ..Default::default()
            };
            let idx_rect = D2D_RECT_F {
                left: rect.left + 4.0,
                top: rect.top,
                right: rect.left + idx_w,
                bottom: rect.bottom,
            };
            draw_styled_text(
                dc, dwrite, cache, &idx_font, tokens, &(i + 1).to_string(), &idx_rect, 12.5, 600, "center", opacity,
            );
        }

        let mut txt_font = node.font.clone();
        if let Some(fo) = ovr.and_then(|o| o.font.as_ref()) {
            if fo.color.is_some() { txt_font.color = fo.color.clone(); }
            if fo.weight.is_some() { txt_font.weight = fo.weight; }
            if fo.size.is_some() { txt_font.size = fo.size; }
            if fo.family.is_some() { txt_font.family = fo.family.clone(); }
        }
        let txt_rect = D2D_RECT_F {
            left: rect.left + idx_w + 1.0,
            top: rect.top,
            right: rect.right - 6.0,
            bottom: rect.bottom,
        };
        draw_styled_text(
            dc, dwrite, cache, &txt_font, tokens, cand.display_str(), &txt_rect, 16.0, 500, "left", opacity,
        );

        frame.hits.push(HitRegion {
            left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom,
            kind: HitKind::Candidate(i),
        });

        if is_vertical {
            cy += item_h + gap;
        } else {
            cx += iw + gap;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_expanded_candidate_list(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    node: &SkinNode,
    inner: &D2D_RECT_F,
    tokens: &SkinTokens,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
    frame: &mut SurfaceFrameInfo,
    opacity: f32,
    is_vertical: bool,
    show_idx: bool,
    idx_w: f32,
    gap: f32,
    item_h: f32,
    base_rad: f32,
) {
    let row_pad_x = 6.0f32;
    let row_pad_y = 2.0f32;
    let row_gap = 4.0f32;
    let row_rad = (base_rad + 1.5).min(10.0);
    let mut row_bg = resolve_d2d_color("$colors.accent_soft", tokens, [0.388, 0.400, 0.945, 0.14]);
    row_bg.a *= opacity;
    let mut row_bd = resolve_d2d_color("$colors.accent_border", tokens, [0.388, 0.400, 0.945, 0.38]);
    row_bd.a *= opacity;
    let mut row_bar = resolve_d2d_color("$colors.accent", tokens, [0.310, 0.275, 0.898, 0.95]);
    row_bar.a *= opacity;

    let stride = rs.view.page_size.max(1);

    if is_vertical {
        let mut col_x = inner.left;
        for (row_idx, row) in rs.view.expanded_rows.iter().enumerate() {
            let is_active_row = row_idx == rs.view.expanded_active_row;
            let page_num = rs.view.expanded_start_page + row_idx;
            let mut max_iw = 0.0f32;
            for c in row {
                let (tw, _) = measure_styled_text(dwrite, cache, &node.font, tokens, c.display_str(), 16.0, 500);
                max_iw = max_iw.max(idx_w + tw + 18.0);
            }
            let col_w = max_iw + row_pad_x * 2.0;
            let col_rect = D2D_RECT_F {
                left: col_x,
                top: inner.top,
                right: col_x + col_w,
                bottom: inner.bottom,
            };
            if is_active_row {
                unsafe {
                    if let Ok(br) = dc.CreateSolidColorBrush(&row_bg, None) {
                        dc.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: col_rect, radiusX: row_rad, radiusY: row_rad },
                            &br,
                        );
                    }
                    if let Ok(br) = dc.CreateSolidColorBrush(&row_bd, None) {
                        dc.DrawRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: col_rect.left + 0.5,
                                    top: col_rect.top + 0.5,
                                    right: col_rect.right - 0.5,
                                    bottom: col_rect.bottom - 0.5,
                                },
                                radiusX: row_rad,
                                radiusY: row_rad,
                            },
                            &br,
                            1.0,
                            None,
                        );
                    }
                    if let Ok(br) = dc.CreateSolidColorBrush(&row_bar, None) {
                        let bar = D2D_RECT_F {
                            left: col_rect.left + 6.0,
                            top: col_rect.top + 1.5,
                            right: col_rect.right - 6.0,
                            bottom: col_rect.top + 4.5,
                        };
                        dc.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: bar, radiusX: 1.5, radiusY: 1.5 },
                            &br,
                        );
                    }
                }
            }
            let mut cy = inner.top + row_pad_y;
            let row_op = if is_active_row { opacity } else { opacity * 0.84 };
            let idx_op = if is_active_row { opacity } else { opacity * 0.50 };
            for (col_idx, cand) in row.iter().enumerate() {
                let rect = D2D_RECT_F {
                    left: col_x + row_pad_x,
                    top: cy,
                    right: col_x + row_pad_x + max_iw,
                    bottom: cy + item_h,
                };
                let flat_idx = row_idx * stride + col_idx;
                let is_sel = is_active_row && col_idx == rs.view.selected_in_page;
                let is_hov = rs.hover_cand == Some(flat_idx);
                draw_single_candidate_item(
                    dc, dwrite, node, &rect, tokens, cache, cand, col_idx,
                    is_sel, is_hov, show_idx, idx_w, base_rad, row_op, idx_op,
                );
                frame.hits.push(HitRegion {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                    kind: HitKind::ExpandedCandidate {
                        page: page_num,
                        slot: col_idx,
                        flat_idx,
                    },
                });
                cy += item_h + gap;
            }
            col_x += col_w + row_gap;
        }
        return;
    }

    let row_h = item_h + row_pad_y * 2.0;
    let mut ry = inner.top;
    for (row_idx, row) in rs.view.expanded_rows.iter().enumerate() {
        let is_active_row = row_idx == rs.view.expanded_active_row;
        let page_num = rs.view.expanded_start_page + row_idx;
        let row_rect = D2D_RECT_F {
            left: inner.left,
            top: ry,
            right: inner.right,
            bottom: ry + row_h,
        };
        if is_active_row {
            unsafe {
                if let Ok(br) = dc.CreateSolidColorBrush(&row_bg, None) {
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT { rect: row_rect, radiusX: row_rad, radiusY: row_rad },
                        &br,
                    );
                }
                if let Ok(br) = dc.CreateSolidColorBrush(&row_bd, None) {
                    dc.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: row_rect.left + 0.5,
                                top: row_rect.top + 0.5,
                                right: row_rect.right - 0.5,
                                bottom: row_rect.bottom - 0.5,
                            },
                            radiusX: row_rad,
                            radiusY: row_rad,
                        },
                        &br,
                        1.0,
                        None,
                    );
                }
                if let Ok(br) = dc.CreateSolidColorBrush(&row_bar, None) {
                    let bar = D2D_RECT_F {
                        left: row_rect.left + 2.0,
                        top: row_rect.top + 6.0,
                        right: row_rect.left + 5.0,
                        bottom: row_rect.bottom - 6.0,
                    };
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT { rect: bar, radiusX: 1.5, radiusY: 1.5 },
                        &br,
                    );
                }
            }
        }

        let mut cx = inner.left + row_pad_x + 2.0;
        let cy = ry + row_pad_y;
        let row_op = if is_active_row { opacity } else { opacity * 0.84 };
        let idx_op = if is_active_row { opacity } else { opacity * 0.50 };
        for (col_idx, cand) in row.iter().enumerate() {
            let (tw, _) = measure_styled_text(dwrite, cache, &node.font, tokens, cand.display_str(), 16.0, 500);
            let iw = idx_w + tw + 18.0;
            let rect = D2D_RECT_F {
                left: cx,
                top: cy,
                right: cx + iw,
                bottom: cy + item_h,
            };
            let flat_idx = row_idx * stride + col_idx;
            let is_sel = is_active_row && col_idx == rs.view.selected_in_page;
            let is_hov = rs.hover_cand == Some(flat_idx);
            draw_single_candidate_item(
                dc, dwrite, node, &rect, tokens, cache, cand, col_idx,
                is_sel, is_hov, show_idx, idx_w, base_rad, row_op, idx_op,
            );
            frame.hits.push(HitRegion {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
                kind: HitKind::ExpandedCandidate {
                    page: page_num,
                    slot: col_idx,
                    flat_idx,
                },
            });
            cx += iw + gap;
        }
        ry += row_h + row_gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_single_candidate_item(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    node: &SkinNode,
    rect: &D2D_RECT_F,
    tokens: &SkinTokens,
    cache: &mut MediaCache,
    cand: &crate::protocol::UiCandidate,
    slot_idx: usize,
    is_sel: bool,
    is_hov: bool,
    show_idx: bool,
    idx_w: f32,
    base_rad: f32,
    text_opacity: f32,
    idx_opacity: f32,
) {
    let ovr = if is_sel {
        node.states.get("selected")
    } else if is_hov {
        node.states.get("hover")
    } else if cand.action.is_some() {
        node.states.get("action")
    } else {
        None
    };
    let st = merge_style(&node.style, ovr);
    let rad = st.radius.map(|r| r.max_radius()).unwrap_or(base_rad);

    if let Some(bg) = &st.background {
        if let Some(br) = create_bg_brush(dc, rect, bg, tokens, text_opacity) {
            unsafe {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: *rect, radiusX: rad, radiusY: rad }, &br);
            }
        }
    }
    if let Some(bd) = &st.border {
        draw_border(dc, rect, st.radius.or(Some(RadiusDef::Uniform(rad))), bd, tokens, text_opacity);
    }

    if show_idx {
        let idx_font = FontStyle {
            family: node.font.family.clone(),
            size: Some((node.font.size.unwrap_or(16.0) - 3.5).max(10.0)),
            weight: Some(600),
            align: Some("center".to_string()),
            color: st.color.clone().or_else(|| node.style.color.clone()),
            ..Default::default()
        };
        let idx_rect = D2D_RECT_F {
            left: rect.left + 4.0,
            top: rect.top,
            right: rect.left + idx_w,
            bottom: rect.bottom,
        };
        draw_styled_text(
            dc, dwrite, cache, &idx_font, tokens, &(slot_idx + 1).to_string(), &idx_rect, 12.5, 600, "center", idx_opacity,
        );
    }

    let mut txt_font = node.font.clone();
    if let Some(fo) = ovr.and_then(|o| o.font.as_ref()) {
        if fo.color.is_some() { txt_font.color = fo.color.clone(); }
        if fo.weight.is_some() { txt_font.weight = fo.weight; }
        if fo.size.is_some() { txt_font.size = fo.size; }
        if fo.family.is_some() { txt_font.family = fo.family.clone(); }
    }
    let txt_rect = D2D_RECT_F {
        left: rect.left + idx_w + 1.0,
        top: rect.top,
        right: rect.right - 6.0,
        bottom: rect.bottom,
    };
    draw_styled_text(
        dc, dwrite, cache, &txt_font, tokens, cand.display_str(), &txt_rect, 16.0, 500, "left", text_opacity,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_kb_canvas(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    surface: &SurfaceDef,
    tokens: &SkinTokens,
    rs: &RenderState<'_>,
    cache: &mut MediaCache,
    canvas: &D2D_RECT_F,
    opacity: f32,
) {
    let Some(layout) = rs.kb_layout else {
        return;
    };
    let kt = surface.keyboard_theme.clone().unwrap_or_default();
    let cw = canvas.right - canvas.left;
    let ch = canvas.bottom - canvas.top;
    let gap = kt.key_gap.unwrap_or(4.0);
    let key_r = kt.key_radius.unwrap_or(7.0);

    let letter_bg = resolve_d2d_color(kt.letter_bg.as_deref().unwrap_or("$colors.kb_letter_bg"), tokens, [1.0, 1.0, 1.0, 0.96]);
    let letter_fg = resolve_d2d_color(kt.letter_fg.as_deref().unwrap_or("$colors.kb_letter_fg"), tokens, [0.06, 0.09, 0.16, 0.95]);
    let border_col = resolve_d2d_color(kt.letter_border.as_deref().unwrap_or("$colors.kb_letter_border"), tokens, [0.06, 0.09, 0.16, 0.1]);
    let hover_bg = resolve_d2d_color(kt.hover_bg.as_deref().unwrap_or("$colors.kb_hover_bg"), tokens, [0.39, 0.4, 0.95, 0.2]);
    let press_bg = resolve_d2d_color(kt.pressed_bg.as_deref().unwrap_or("$colors.kb_pressed_bg"), tokens, [0.31, 0.27, 0.9, 0.9]);
    let key_font = kt.key_font.unwrap_or(FontStyle { size: Some(17.5), weight: Some(600), align: Some("center".to_string()), ..Default::default() });

    let mut hit_key_char = None;
    if let Some((nx, ny)) = rs.kb_hover_norm {
        let mut best_d = f64::MAX;
        for k in &layout.keys {
            let d = (k.x - nx).hypot(k.y - ny);
            if d < best_d {
                best_d = d;
                hit_key_char = Some(k.key);
            }
        }
    }

    for k in &layout.keys {
        let kw = (k.width as f32 * cw - gap).max(16.0);
        let kh = (k.height as f32 * ch - gap).max(18.0);
        let kl = canvas.left + k.x as f32 * cw - kw * 0.5;
        let kt_top = canvas.top + k.y as f32 * ch - kh * 0.5;
        let kr = D2D_RECT_F {
            left: kl,
            top: kt_top,
            right: kl + kw,
            bottom: kt_top + kh,
        };
        let is_hot = hit_key_char == Some(k.key);
        let mut bg = if is_hot {
            if rs.kb_pressing { press_bg } else { hover_bg }
        } else {
            letter_bg
        };
        bg.a *= opacity;
        unsafe {
            if let Ok(b) = dc.CreateSolidColorBrush(&bg, None) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: kr, radiusX: key_r, radiusY: key_r }, &b);
            }
            if let Ok(bd) = dc.CreateSolidColorBrush(&border_col, None) {
                dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: kr, radiusX: key_r, radiusY: key_r }, &bd, kt.letter_border_width.unwrap_or(1.0), None);
            }
        }
        let mut fnt = key_font.clone();
        fnt.align = Some("center".to_string());
        let label = k.key.to_ascii_uppercase().to_string();
        let fg = if is_hot && rs.kb_pressing {
            D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: opacity }
        } else {
            D2D1_COLOR_F { r: letter_fg.r, g: letter_fg.g, b: letter_fg.b, a: letter_fg.a * opacity }
        };
        if let Some(fmt) = cache.get_text_format(dwrite, &fnt, tokens, 17.5, 600, "center") {
            unsafe {
                if let Ok(br) = dc.CreateSolidColorBrush(&fg, None) {
                    draw_text_in_rect(dc, dwrite, &fmt, &label, &kr, &br.into(), false);
                }
            }
        }
    }
}

fn draw_frame_in_rect(
    dc: &ID2D1DeviceContext,
    frame: &crate::skin_media::DecodedFrame,
    rect: &D2D_RECT_F,
    fit: Option<&str>,
    opacity: f32,
) {
    let Some(bmp) = upload_bgra_bitmap(dc, frame) else {
        return;
    };
    let rw = (rect.right - rect.left).max(1.0);
    let rh = (rect.bottom - rect.top).max(1.0);
    let fw = frame.width.max(1) as f32;
    let fh = frame.height.max(1) as f32;

    let dst = match fit.unwrap_or("contain") {
        "stretch" => *rect,
        "cover" => *rect,
        _ => {
            let scale = (rw / fw).min(rh / fh);
            let dw = fw * scale;
            let dh = fh * scale;
            let dx = rect.left + (rw - dw) * 0.5;
            let dy = rect.top + (rh - dh) * 0.5;
            D2D_RECT_F {
                left: dx,
                top: dy,
                right: dx + dw,
                bottom: dy + dh,
            }
        }
    };
    unsafe {
        let bmp_base = bmp.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>().ok();
        if let Some(b) = bmp_base {
            dc.DrawBitmap(
                &b,
                Some(&dst),
                opacity.clamp(0.0, 1.0),
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
        }
    }
}

/// Draw a seamless 9-slice (`[top, right, bottom, left]`) stretchable image background.
///
/// Resamples all 9 slices on the CPU into a single contiguous premultiplied BGRA8 buffer
/// and draws it in ONE `DrawBitmap` call, eliminating the sub-pixel seam cracks ("# lines")
/// that Direct2D produces when drawing 9 adjacent floating-point rectangles independently
/// at fractional DPI scales (125% / 150% / 175%).
fn draw_nine_slice_frame(
    dc: &ID2D1DeviceContext,
    frame: &crate::skin_media::DecodedFrame,
    rect: &D2D_RECT_F,
    slice: [f32; 4],
    opacity: f32,
) {
    let fw = frame.width.max(1) as usize;
    let fh = frame.height.max(1) as usize;
    let rw = (rect.right - rect.left).max(1.0);
    let rh = (rect.bottom - rect.top).max(1.0);
    let out_w = rw.ceil().clamp(1.0, 2048.0) as usize;
    let out_h = rh.ceil().clamp(1.0, 2048.0) as usize;

    let st = slice[0].clamp(0.0, (fh as f32) * 0.49);
    let sr = slice[1].clamp(0.0, (fw as f32) * 0.49);
    let sb = slice[2].clamp(0.0, (fh as f32) * 0.49);
    let sl = slice[3].clamp(0.0, (fw as f32) * 0.49);

    let dt = st.min(out_h as f32 * 0.49);
    let dr = sr.min(out_w as f32 * 0.49);
    let db = sb.min(out_h as f32 * 0.49);
    let dl = sl.min(out_w as f32 * 0.49);

    let map_axis = |dst_i: usize, dst_len: f32, d0: f32, d1: f32, src_len: f32, s0: f32, s1: f32| -> f32 {
        let p = dst_i as f32 + 0.5;
        let max_s = (src_len - 1.0).max(0.0);
        let mapped = if p <= d0 {
            if d0 > 0.0 { p * (s0 / d0) } else { 0.0 }
        } else if p >= dst_len - d1 {
            let tail = dst_len - p;
            src_len - if d1 > 0.0 { tail * (s1 / d1) } else { 0.0 }
        } else {
            let mid_dst = (dst_len - d0 - d1).max(1e-4);
            let mid_src = (src_len - s0 - s1).max(1e-4);
            s0 + (p - d0) * (mid_src / mid_dst)
        };
        (mapped - 0.5).clamp(0.0, max_s)
    };

    let mut x_map = Vec::with_capacity(out_w);
    for x in 0..out_w {
        x_map.push(map_axis(x, out_w as f32, dl, dr, fw as f32, sl, sr));
    }
    let mut y_map = Vec::with_capacity(out_h);
    for y in 0..out_h {
        y_map.push(map_axis(y, out_h as f32, dt, db, fh as f32, st, sb));
    }

    let src = &frame.bgra_premul;
    let mut out = vec![0u8; out_w * out_h * 4];
    for (y, &sy) in y_map.iter().enumerate() {
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(fh - 1);
        let fy = sy - y0 as f32;
        let row0 = y0 * fw * 4;
        let row1 = y1 * fw * 4;
        let out_row = y * out_w * 4;
        for (x, &sx) in x_map.iter().enumerate() {
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(fw - 1);
            let fx = sx - x0 as f32;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;
            let oi = out_row + x * 4;
            for ch in 0..4 {
                let v = src[i00 + ch] as f32 * w00
                    + src[i10 + ch] as f32 * w10
                    + src[i01 + ch] as f32 * w01
                    + src[i11 + ch] as f32 * w11;
                out[oi + ch] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let composed = crate::skin_media::DecodedFrame {
        width: out_w as u32,
        height: out_h as u32,
        bgra_premul: out,
        delay_ms: 0,
    };
    let Some(bmp) = upload_bgra_bitmap(dc, &composed) else {
        return;
    };
    let Ok(b) = bmp.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>() else {
        return;
    };
    unsafe {
        dc.DrawBitmap(
            &b,
            Some(rect),
            opacity.clamp(0.0, 1.0),
            D2D1_INTERPOLATION_MODE_LINEAR,
            None,
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_styled_text(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    cache: &mut MediaCache,
    font: &FontStyle,
    tokens: &SkinTokens,
    text: &str,
    rect: &D2D_RECT_F,
    default_size: f32,
    default_weight: u32,
    default_align: &str,
    opacity: f32,
) {
    if text.is_empty() {
        return;
    }
    let Some(fmt) = cache.get_text_format(dwrite, font, tokens, default_size, default_weight, default_align) else {
        return;
    };
    let color_raw = font.color.as_deref().unwrap_or("$colors.text_primary");
    let mut col = resolve_d2d_color(color_raw, tokens, [0.06, 0.09, 0.16, 0.95]);
    col.a *= opacity.clamp(0.0, 1.0);
    let enable_emoji = font.enable_color_emoji.unwrap_or(true);
    unsafe {
        if let Ok(br) = dc.CreateSolidColorBrush(&col, None) {
            draw_text_in_rect(dc, dwrite, &fmt, text, rect, &br.into(), enable_emoji);
        }
    }
}

fn merge_style(base: &NodeStyle, ovr: Option<&NodeStyleOverride>) -> NodeStyle {
    let mut out = base.clone();
    if let Some(o) = ovr {
        if o.background.is_some() { out.background = o.background.clone(); }
        if o.border.is_some() { out.border = o.border.clone(); }
        if o.radius.is_some() { out.radius = o.radius; }
        if let Some(sh) = &o.shadows { out.shadows = sh.clone(); }
        if o.opacity.is_some() { out.opacity = o.opacity; }
        if o.color.is_some() { out.color = o.color.clone(); }
    }
    out
}

fn format_now_clock(fmt: &str) -> String {
    unsafe {
        let st = windows::Win32::System::SystemInformation::GetLocalTime();
        fmt.replace("HH", &format!("{:02}", st.wHour))
            .replace("mm", &format!("{:02}", st.wMinute))
            .replace("ss", &format!("{:02}", st.wSecond))
    }
}

/// Render a mock preview PNG of any skin JSON using the real Direct2D 1.1 engine.
pub fn render_preview_png(
    skin: &SkinPackage,
    skin_dir: Option<&Path>,
    surface_name: &str,
    dark: bool,
) -> Result<Vec<u8>, String> {
    let renderer = D2dRenderer::new()?;
    let mut cache = MediaCache::new();
    let mock_view = CandidateViewState {
        visible: true,
        committed_prefix: "今天".to_string(),
        raw_display: "ni'hc".to_string(),
        preedit_text: "ni'hc".to_string(),
        single_char_only: false,
        candidates: vec![
            crate::protocol::UiCandidate {
                text: "你好".to_string(),
                display_text: None,
                score: 1.0,
                segments: vec![
                    crate::protocol::UiSegment { raw: "ni".into(), text: "你".into(), channel: ChannelKind::Shuangpin },
                    crate::protocol::UiSegment { raw: "hc".into(), text: "好".into(), channel: ChannelKind::Shuangpin },
                ],
                action: None,
            },
            crate::protocol::UiCandidate {
                text: "拟好".to_string(), display_text: None, score: 0.8, segments: vec![], action: None,
            },
            crate::protocol::UiCandidate {
                text: "泥号".to_string(), display_text: None, score: 0.6, segments: vec![], action: None,
            },
            crate::protocol::UiCandidate {
                text: "你好世界".to_string(), display_text: None, score: 0.5, segments: vec![], action: None,
            },
        ],
        page: 0,
        page_size: 7,
        selected_in_page: 0,
        total_pages: 3,
        caret: [0, 0, 2, 24],
        passthrough: false,
        last_touch: None,
        active_scheme: "xiaohe".to_string(),
        active_layout: "qwerty".to_string(),
        ai_suggestion: Some("天气不错".to_string()),
        ..Default::default()
    };
    let kb_layout = KeyboardLayout::qwerty_staggered();
    let rs = RenderState {
        view: &mock_view,
        is_dark: dark,
        time_ms: 800,
        skin_dir,
        hover_cand: Some(1),
        hover_action: None,
        punctuation_mode: PunctuationMode::Chinese,
        script_mode: ScriptMode::Simplified,
        today_chars: 1280,
        wpm: 68,
        kb_layout: Some(&kb_layout),
        kb_hover_norm: None,
        kb_last_tap_norm: None,
        kb_pressing: false,
    };

    let dwrite = renderer.dwrite();
    let mut frame = measure_surface(skin, surface_name, &rs, dwrite, &mut cache);
    let dpi_scale = 1.5f32;
    let px_w = (frame.win_w_dip * dpi_scale).ceil().max(1.0) as u32;
    let px_h = (frame.win_h_dip * dpi_scale).ceil().max(1.0) as u32;

    let bgra = renderer
        .render_to_bgra(px_w, px_h, dpi_scale, |dc, dw| {
            draw_surface(dc, dw, skin, surface_name, &mut frame, &rs, &mut cache);
        })
        .ok_or_else(|| "Direct2D 预览渲染返回空图像".to_string())?;

    bgra_premul_to_png(px_w, px_h, &bgra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zime_runtime::skin::SkinManager;

    #[test]
    fn renders_default_and_cloud_skins_to_png() {
        let default_skin = SkinManager::builtin_default_skin();
        for surface in ["candidate", "soft_keyboard", "status_bar"] {
            for dark in [false, true] {
                let png = render_preview_png(&default_skin, None, surface, dark)
                    .expect("default skin preview should succeed");
                assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "valid PNG header");
                assert!(png.len() > 1500, "non-trivial PNG bytes for {surface}/{dark}");
            }
        }

        let cloud_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..\\..\\zime-packs\\skins");
        for id in ["paper-minimal", "cyber-neon", "sakura-motion"] {
            let p = cloud_root.join(id).join("skin.json");
            if !p.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&p).expect("read cloud skin");
            let pkg: SkinPackage = serde_json::from_str(&text).expect("parse cloud skin");
            assert!(pkg.validate().valid, "cloud skin {id} invalid");
            let png = render_preview_png(&pkg, Some(&cloud_root.join(id)), "candidate", true)
                .expect("cloud skin candidate preview");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(png.len() > 1500, "cloud skin {id} rendered non-empty image");
        }

        // Regression test: vertical candidate list (paper-minimal) MUST expand card height
        // to fit ALL candidates without overlapping the AI suggestion pill or overflowing.
        let paper_path = cloud_root.join("paper-minimal").join("skin.json");
        if paper_path.is_file() {
            let pkg: SkinPackage =
                serde_json::from_str(&std::fs::read_to_string(&paper_path).unwrap()).unwrap();
            let renderer = D2dRenderer::new().unwrap();
            let mut cache = MediaCache::new();
            let cands: Vec<crate::protocol::UiCandidate> = (0..7)
                .map(|i| crate::protocol::UiCandidate {
                    text: format!("竖直测试{i}"),
                    display_text: None,
                    score: 1.0 - i as f64 * 0.1,
                    segments: vec![],
                    action: None,
                })
                .collect();
            let view = CandidateViewState {
                visible: true,
                raw_display: "uu'vi'ce'ui".to_string(),
                candidates: cands,
                page: 0,
                page_size: 7,
                selected_in_page: 0,
                total_pages: 5,
                ai_suggestion: Some("竖直测试".to_string()),
                ..Default::default()
            };
            let rs = RenderState {
                view: &view,
                is_dark: false,
                time_ms: 0,
                skin_dir: Some(&cloud_root.join("paper-minimal")),
                hover_cand: None,
                hover_action: None,
                punctuation_mode: PunctuationMode::Chinese,
                script_mode: ScriptMode::Simplified,
                today_chars: 100,
                wpm: 60,
                kb_layout: None,
                kb_hover_norm: None,
                kb_last_tap_norm: None,
                kb_pressing: false,
            };
            let mut frame = measure_surface(&pkg, "candidate", &rs, renderer.dwrite(), &mut cache);
            assert!(
                frame.card_h > 260.0,
                "vertical 7-candidate card height too small: {}",
                frame.card_h
            );
            let px_w = (frame.win_w_dip).ceil() as u32;
            let px_h = (frame.win_h_dip).ceil() as u32;
            let _ = renderer.render_to_bgra(px_w, px_h, 1.0, |dc, dw| {
                draw_surface(dc, dw, &pkg, "candidate", &mut frame, &rs, &mut cache);
            });
            let last_cand_bottom = frame
                .hits
                .iter()
                .filter_map(|h| match h.kind {
                    HitKind::Candidate(_) => Some(h.bottom),
                    _ => None,
                })
                .fold(0.0f32, f32::max);
            let ai_hit = frame
                .hits
                .iter()
                .find(|h| h.kind == HitKind::AiSuggestion)
                .expect("AI suggestion hit region should exist");
            assert!(
                last_cand_bottom <= ai_hit.top + 0.5,
                "vertical candidates ({last_cand_bottom}) overlapped AI pill ({})",
                ai_hit.top
            );
            assert!(
                ai_hit.bottom <= frame.card_origin_y + frame.card_h + 0.5,
                "AI pill ({}) overflowed card bottom ({})",
                ai_hit.bottom,
                frame.card_origin_y + frame.card_h
            );
        }

        // Optional local skin visual dump (used when ZIME_DUMP_SKIN_DIR & ZIME_DUMP_OUT_DIR are set)
        if let (Ok(sdir), Ok(odir)) = (
            std::env::var("ZIME_DUMP_SKIN_DIR"),
            std::env::var("ZIME_DUMP_OUT_DIR"),
        ) {
            let sroot = Path::new(&sdir);
            let out = Path::new(&odir);
            let _ = std::fs::create_dir_all(out);
            let pkg: SkinPackage =
                serde_json::from_str(&std::fs::read_to_string(sroot.join("skin.json")).unwrap())
                    .unwrap();
            assert!(pkg.validate().valid, "dumped skin invalid: {:?}", pkg.validate().errors);
            for surf in ["candidate", "soft_keyboard", "status_bar"] {
                let png = render_preview_png(&pkg, Some(sroot), surf, false)
                    .expect("dump surface render failed");
                std::fs::write(out.join(format!("{surf}.png")), png).unwrap();
            }
        }
    }

    #[test]
    fn expanded_multi_row_candidate_layout_and_hit_regions() {
        let renderer = D2dRenderer::new().expect("D2D renderer init");
        let skin = zime_runtime::skin::SkinManager::builtin_default_skin();
        let make_row = |prefix: &str| -> Vec<crate::protocol::UiCandidate> {
            (1..=5)
                .map(|i| crate::protocol::UiCandidate {
                    text: format!("{prefix}{i}"),
                    display_text: None,
                    score: 1.0,
                    segments: vec![],
                    action: None,
                })
                .collect()
        };
        let row0 = make_row("一");
        let row1 = make_row("二");
        let row2 = make_row("三");

        let collapsed_view = CandidateViewState {
            visible: true,
            raw_display: "ni".to_string(),
            candidates: row0.clone(),
            page: 0,
            page_size: 7,
            selected_in_page: 0,
            total_pages: 3,
            ..Default::default()
        };
        let expanded_view = CandidateViewState {
            visible: true,
            raw_display: "ni".to_string(),
            candidates: row1.clone(),
            page: 1,
            page_size: 7,
            selected_in_page: 0,
            total_pages: 3,
            expanded: true,
            expanded_rows: vec![row0, row1, row2],
            expanded_active_row: 1,
            expanded_start_page: 0,
            ..Default::default()
        };

        let mut cache = MediaCache::new();
        let rs_col = RenderState {
            view: &collapsed_view,
            is_dark: false,
            time_ms: 0,
            skin_dir: None,
            hover_cand: None,
            hover_action: None,
            punctuation_mode: PunctuationMode::Chinese,
            script_mode: ScriptMode::Simplified,
            today_chars: 0,
            wpm: 0,
            kb_layout: None,
            kb_hover_norm: None,
            kb_last_tap_norm: None,
            kb_pressing: false,
        };
        let f_col = measure_surface(&skin, "candidate", &rs_col, renderer.dwrite(), &mut cache);

        let rs_exp = RenderState {
            view: &expanded_view,
            ..rs_col
        };
        let mut f_exp = measure_surface(&skin, "candidate", &rs_exp, renderer.dwrite(), &mut cache);
        assert!(
            f_exp.card_h > f_col.card_h + 60.0,
            "expanded 3-row card height ({}) should be significantly taller than collapsed ({})",
            f_exp.card_h,
            f_col.card_h
        );

        let px_w = f_exp.win_w_dip.ceil().max(1.0) as u32;
        let px_h = f_exp.win_h_dip.ceil().max(1.0) as u32;
        let _bgra = renderer
            .render_to_bgra(px_w, px_h, 1.0, |dc, dw| {
                draw_surface(dc, dw, &skin, "candidate", &mut f_exp, &rs_exp, &mut cache);
            })
            .expect("expanded render failed");

        let exp_hits: Vec<_> = f_exp
            .hits
            .iter()
            .filter_map(|h| match h.kind {
                HitKind::ExpandedCandidate { page, slot, .. } => Some((page, slot, h.top, h.bottom)),
                _ => None,
            })
            .collect();
        assert_eq!(exp_hits.len(), 15, "expected 3 rows x 5 candidates hit regions");
        let row0_top = exp_hits.iter().find(|x| x.0 == 0 && x.1 == 0).unwrap().2;
        let row1_top = exp_hits.iter().find(|x| x.0 == 1 && x.1 == 0).unwrap().2;
        let row2_top = exp_hits.iter().find(|x| x.0 == 2 && x.1 == 0).unwrap().2;
        assert!(row0_top < row1_top && row1_top < row2_top, "expanded rows must stack vertically");
    }
}
