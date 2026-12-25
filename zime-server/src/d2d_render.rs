use windows::core::{w, Interface};
use windows::Win32::Foundation::{HWND, POINT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Brush, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_MAP_OPTIONS_READ,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SetWindowPos, ShowWindow, UpdateLayeredWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SW_SHOWNOACTIVATE, ULW_ALPHA,
};
use windows_numerics::Vector2;

/// Shared Direct2D 1.1+ (`ID2D1DeviceContext`) + DirectWrite offscreen renderer.
///
/// Why `ID2D1DeviceContext` (via D3D11 WARP) instead of legacy `ID2D1DCRenderTarget`:
/// - `ID2D1DCRenderTarget` is a Direct2D 1.0 GDI-interop target that does NOT support
///   Windows 11's COLRv1 vector-gradient color fonts (`Segoe UI Emoji`), causing newer
///   Unicode 13–16 emojis to fail or render differently from modern apps (Edge/WinUI/Notepad).
/// - `ID2D1DeviceContext` natively supports COLRv1, COLRv0, SVG, CBDT, and SBIX color glyphs,
///   matching the exact emoji appearance after committing text into target Windows 11 apps.
/// - Using `D3D_DRIVER_TYPE_WARP` keeps rendering fast (<1ms for candidate/keyboard cards),
///   immune to GPU device-lost events, and avoids GPU->CPU stalls when updating layered windows.
pub struct D2dRenderer {
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    dc: ID2D1DeviceContext,
    dwrite: IDWriteFactory,
}

impl D2dRenderer {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut d3d_device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                None,
            )
            .map_err(|e| format!("D3D11CreateDevice(WARP) failed: {}", e))?;
            let d3d_device = d3d_device.ok_or("D3D11CreateDevice returned None")?;
            let dxgi_device: IDXGIDevice = d3d_device
                .cast()
                .map_err(|e| format!("Cast IDXGIDevice failed: {}", e))?;

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory1 failed: {}", e))?;
            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_device)
                .map_err(|e| format!("CreateDevice failed: {}", e))?;
            let dc = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .map_err(|e| format!("CreateDeviceContext failed: {}", e))?;

            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory failed: {}", e))?;

            Ok(Self {
                _d2d_factory: d2d_factory,
                _d2d_device: d2d_device,
                dc,
                dwrite,
            })
        }
    }

    pub fn create_text_format(
        &self,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        center: bool,
    ) -> Result<IDWriteTextFormat, String> {
        unsafe {
            let fmt = self
                .dwrite
                .CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("zh-CN"),
                )
                .map_err(|e| e.to_string())?;
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetTextAlignment(if center {
                DWRITE_TEXT_ALIGNMENT_CENTER
            } else {
                DWRITE_TEXT_ALIGNMENT_LEADING
            });
            Ok(fmt)
        }
    }

    /// Measure text using the exact same Emoji-aware `IDWriteTextLayout` used for drawing.
    pub fn measure_text(&self, fmt: &IDWriteTextFormat, text: &str) -> (f32, f32) {
        measure_text_with_emoji(&self.dwrite, fmt, text)
    }

    pub fn dwrite(&self) -> &IDWriteFactory {
        &self.dwrite
    }

    /// Render into a premultiplied BGRA8 buffer of `(px_w * px_h * 4)` bytes.
    pub fn render_to_bgra<F>(
        &self,
        px_w: u32,
        px_h: u32,
        dpi_scale: f32,
        draw: F,
    ) -> Option<Vec<u8>>
    where
        F: FnOnce(&ID2D1DeviceContext, &IDWriteFactory),
    {
        if px_w == 0 || px_h == 0 {
            return None;
        }
        unsafe {
            let dpi = 96.0 * dpi_scale;
            let pixel_format = D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            };
            let size = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
                width: px_w,
                height: px_h,
            };

            let target_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: pixel_format,
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let target_bmp: ID2D1Bitmap1 = self
                .dc
                .CreateBitmap(size, None, 0, &target_props)
                .ok()?;

            let staging_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: pixel_format,
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let staging_bmp: ID2D1Bitmap1 = self
                .dc
                .CreateBitmap(size, None, 0, &staging_props)
                .ok()?;

            self.dc.SetTarget(&target_bmp);
            self.dc.SetDpi(dpi, dpi);
            self.dc.BeginDraw();
            self.dc.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            draw(&self.dc, &self.dwrite);

            let end_res = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            if end_res.is_err() {
                return None;
            }

            let src_rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_U {
                left: 0,
                top: 0,
                right: px_w,
                bottom: px_h,
            };
            let dst_pt = windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2U { x: 0, y: 0 };
            staging_bmp
                .CopyFromBitmap(Some(&dst_pt), &target_bmp, Some(&src_rect))
                .ok()?;

            let mapped = staging_bmp.Map(D2D1_MAP_OPTIONS_READ).ok()?;
            let row_bytes = (px_w as usize) * 4;
            let mut out = vec![0u8; row_bytes * (px_h as usize)];
            let pitch = mapped.pitch as usize;
            let src_base = mapped.bits;
            for y in 0..(px_h as usize) {
                let src_row = std::slice::from_raw_parts(src_base.add(y * pitch), row_bytes);
                out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
            }
            let _ = staging_bmp.Unmap();
            Some(out)
        }
    }

    /// Render and present directly to a `WS_EX_LAYERED` Win32 popup window via `UpdateLayeredWindow`.
    pub fn render_to_layered_window<F>(
        &self,
        hwnd: HWND,
        win_x: i32,
        win_y: i32,
        px_w: i32,
        px_h: i32,
        dpi_scale: f32,
        draw: F,
    ) where
        F: FnOnce(&ID2D1DeviceContext, &IDWriteFactory),
    {
        if px_w <= 0 || px_h <= 0 {
            return;
        }
        let Some(pixels) = self.render_to_bgra(px_w as u32, px_h as u32, dpi_scale, draw) else {
            return;
        };

        unsafe {
            let hdc_mem = CreateCompatibleDC(None);
            if hdc_mem.is_invalid() {
                return;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px_w,
                    biHeight: -px_h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
            let Ok(hbm) = CreateDIBSection(Some(hdc_mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(hdc_mem);
                return;
            };
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
            }
            let old_obj = SelectObject(hdc_mem, hbm.into());

            let dst_pt = POINT { x: win_x, y: win_y };
            let src_pt = POINT { x: 0, y: 0 };
            let sz = SIZE { cx: px_w, cy: px_h };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst_pt),
                Some(&sz),
                Some(hdc_mem),
                Some(&src_pt),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            SelectObject(hdc_mem, old_obj);
            let _ = DeleteObject(hbm.into());
            let _ = DeleteDC(hdc_mem);
        }
    }
}

/// Create an `IDWriteTextLayout` that explicitly maps emoji clusters (including VS16, ZWJ,
/// keycap, and default-emoji-presentation codepoints) to `"Segoe UI Emoji"` so `Microsoft YaHei UI`
/// or `Segoe UI Symbol` monochrome glyphs never hijack color emoji rendering.
pub fn create_emoji_text_layout(
    dwrite: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    text: &str,
    max_width: f32,
    max_height: f32,
) -> Option<IDWriteTextLayout> {
    let wtext: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let layout = dwrite
            .CreateTextLayout(&wtext, fmt, max_width.max(1.0), max_height.max(1.0))
            .ok()?;
        for (start, len) in find_emoji_utf16_ranges(text) {
            let _ = layout.SetFontFamilyName(
                w!("Segoe UI Emoji"),
                DWRITE_TEXT_RANGE {
                    startPosition: start,
                    length: len,
                },
            );
        }
        Some(layout)
    }
}

/// Measure text width and height using the Emoji-aware text layout.
pub fn measure_text_with_emoji(
    dwrite: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    text: &str,
) -> (f32, f32) {
    if text.is_empty() {
        return (0.0, 20.0);
    }
    if let Some(layout) = create_emoji_text_layout(dwrite, fmt, text, 2000.0, 200.0) {
        unsafe {
            let mut m = Default::default();
            if layout.GetMetrics(&mut m).is_ok() {
                return (m.widthIncludingTrailingWhitespace.ceil(), m.height.ceil());
            }
        }
    }
    (text.chars().count() as f32 * 14.0, 22.0)
}

/// Draw text inside `rect` with optional color-font (COLRv1/COLRv0) emoji support.
pub fn draw_text_in_rect(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    text: &str,
    rect: &D2D_RECT_F,
    brush: &ID2D1Brush,
    enable_color_font: bool,
) {
    if text.is_empty() {
        return;
    }
    let w = (rect.right - rect.left).max(1.0);
    let h = (rect.bottom - rect.top).max(1.0);
    let opts = if enable_color_font {
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT
    } else {
        D2D1_DRAW_TEXT_OPTIONS_NONE
    };
    if enable_color_font {
        if let Some(layout) = create_emoji_text_layout(dwrite, fmt, text, w, h) {
            unsafe {
                dc.DrawTextLayout(
                    Vector2 {
                        X: rect.left,
                        Y: rect.top,
                    },
                    &layout,
                    brush,
                    opts,
                );
            }
            return;
        }
    }
    let wtext: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        dc.DrawText(&wtext, fmt, rect, brush, opts, Default::default());
    }
}

/// Helper to construct a Direct2D color from 8-bit RGB and float alpha.
#[inline]
pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

/// Returns true if `c` has Unicode `Emoji_Presentation=Yes` (renders as color emoji by default
/// even without trailing `U+FE0F`). Ordinary CJK punctuation, ASCII, and text-default symbols
/// like `←`, `→`, `★`, `‹`, `›`, `×`, `⌫`, `↵` return false unless followed by `U+FE0F`.
fn is_default_emoji_presentation(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        // Supplementary plane emoji & pictograph blocks (Unicode 6.0 through 16.0+)
        0x1F000..=0x1FAFF
            // BMP Emoji_Presentation=Yes codepoints
            | 0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
    )
}

#[inline]
fn is_emoji_modifier(c: char) -> bool {
    matches!(c as u32, 0x1F3FB..=0x1F3FF | 0xFE0F | 0x20E3 | 0xE0020..=0xE007F)
}

#[inline]
fn is_keycap_base(c: char) -> bool {
    matches!(c, '0'..='9' | '#' | '*')
}

/// Find UTF-16 `(start, len)` spans in `text` that should be rendered with `"Segoe UI Emoji"`.
/// Adjacent emoji clusters are merged into contiguous spans.
pub fn find_emoji_utf16_ranges(text: &str) -> Vec<(u32, u32)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut utf16_offsets = Vec::with_capacity(chars.len() + 1);
    let mut acc = 0u32;
    for &c in &chars {
        utf16_offsets.push(acc);
        acc += c.len_utf16() as u32;
    }
    utf16_offsets.push(acc);

    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let start_i = i;
        let c = chars[i];

        // Respect explicit Text Presentation Selector (U+FE0E)
        let has_vs15 = i + 1 < chars.len() && chars[i + 1] == '\u{FE0E}';

        // 1. Keycap sequence: [0-9#*] + optional U+FE0F + U+20E3
        let is_keycap = is_keycap_base(c)
            && ((i + 1 < chars.len() && chars[i + 1] == '\u{20E3}')
                || (i + 2 < chars.len()
                    && chars[i + 1] == '\u{FE0F}'
                    && chars[i + 2] == '\u{20E3}'));

        // 2. Explicit Emoji Variation Selector-16 (U+FE0F), e.g. ❤️, 👁️, ↖️, ©️, ‼️, ✈️
        let has_vs16 = !c.is_whitespace() && i + 1 < chars.len() && chars[i + 1] == '\u{FE0F}';

        // 3. Default Emoji_Presentation=Yes codepoint (unless overridden by U+FE0E)
        let is_default = !has_vs15 && is_default_emoji_presentation(c);

        if is_keycap || has_vs16 || is_default {
            i += 1;
            // Consume trailing modifiers, VS16, keycap, tag sequences, and ZWJ chains
            loop {
                while i < chars.len() && is_emoji_modifier(chars[i]) {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '\u{200D}' && i + 1 < chars.len() {
                    // Zero-Width Joiner connects the next emoji component into the same cluster
                    i += 2;
                    continue;
                }
                break;
            }
            let s = utf16_offsets[start_i];
            let e = utf16_offsets[i];
            if let Some(last) = ranges.last_mut() {
                if last.0 + last.1 == s {
                    last.1 += e - s;
                } else {
                    ranges.push((s, e - s));
                }
            } else {
                ranges.push((s, e - s));
            }
        } else {
            i += 1;
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_emoji_utf16_ranges() {
        // Pure Chinese & punctuation -> no emoji ranges
        assert!(find_emoji_utf16_ranges("你好，世界！《》——").is_empty());
        assert!(find_emoji_utf16_ranges("‹ › × ⌫ ↵ 123 abc").is_empty());

        // Single supplementary emoji (UTF-16 len 2)
        assert_eq!(find_emoji_utf16_ranges("👍"), vec![(0, 2)]);

        // BMP + VS16 (❤️ = U+2764 + U+FE0F -> UTF-16 len 2)
        assert_eq!(find_emoji_utf16_ranges("❤️"), vec![(0, 2)]);

        // Keycap (1️⃣ = '1' + U+FE0F + U+20E3 -> UTF-16 len 3)
        assert_eq!(find_emoji_utf16_ranges("1️⃣"), vec![(0, 3)]);

        // ZWJ sequence (👨‍🦲 = U+1F468 (2) + U+200D (1) + U+1F9B2 (2) = 5)
        assert_eq!(find_emoji_utf16_ranges("👨‍🦲"), vec![(0, 5)]);

        // Mixed CJK + Emoji (牛🍺 = '牛' (1) + '🍺' (2))
        assert_eq!(find_emoji_utf16_ranges("牛🍺"), vec![(1, 2)]);

        // Mixed CJK + VS16 emoji (斗⬆️ = '斗' (1) + '⬆' (1) + VS16 (1))
        assert_eq!(find_emoji_utf16_ranges("斗⬆️"), vec![(1, 2)]);

        // Explicit text presentation selector U+FE0E is respected
        assert!(find_emoji_utf16_ranges("⚡\u{FE0E}").is_empty());

        // Verify all 1000+ entries in zime-packs/mappings/emoji/emoji_zh.txt are 100% covered
        let dict_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..\\..\\zime-packs\\mappings\\emoji\\emoji_zh.txt");
        if let Ok(content) = std::fs::read_to_string(&dict_path) {
            let mut checked = 0usize;
            for line in content.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                if let Some((_, rhs)) = t.split_once('\t') {
                    for tok in rhs.split_whitespace() {
                        let expected_len: u32 = tok.encode_utf16().count() as u32;
                        let ranges = find_emoji_utf16_ranges(tok);
                        assert_eq!(
                            ranges,
                            vec![(0, expected_len)],
                            "emoji token {:?} was not fully mapped to Segoe UI Emoji",
                            tok
                        );
                        checked += 1;
                    }
                }
            }
            assert!(checked > 1000, "expected >1000 emoji entries, checked {}", checked);
        }
    }

    #[test]
    fn test_render_color_emoji_comparison() {
        let renderer = D2dRenderer::new().expect("D2dRenderer::new should succeed");
        let fmt = renderer
            .create_text_format(24.0, windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT_REGULAR, false)
            .expect("create_text_format");

        let sample = "👍 ❤️ 👁️ 🫣 🫀 🫁 😮‍💨 👨‍🦲 🐦‍🔥 🐻‍❄️ 1️⃣ ↖️ ‼️ ⚡ ⭐ ✅ ✈️ ☀️ ✋ 牛🍺";
        let (w, h) = renderer.measure_text(&fmt, sample);
        assert!(w > 100.0 && h > 16.0, "unexpected metrics: {}x{}", w, h);

        let px_w = (w as u32 + 40).max(640);
        let px_h = 80u32;
        let bgra = renderer
            .render_to_bgra(px_w, px_h, 1.0, |dc, dwrite| unsafe {
                dc.Clear(Some(&D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                }));
                let brush = dc
                    .CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.06,
                            g: 0.09,
                            b: 0.16,
                            a: 1.0,
                        },
                        None,
                    )
                    .unwrap();
                let rect = D2D_RECT_F {
                    left: 16.0,
                    top: 10.0,
                    right: px_w as f32 - 16.0,
                    bottom: px_h as f32 - 10.0,
                };
                draw_text_in_rect(dc, dwrite, &fmt, sample, &rect, &brush.into(), true);
            })
            .expect("render_to_bgra should produce pixels");

        // Verify color pixels exist (not all grayscale!)
        let colored_pixels = bgra
            .chunks_exact(4)
            .filter(|p| {
                let (b, g, r) = (p[0] as i32, p[1] as i32, p[2] as i32);
                (r - g).abs() > 25 || (g - b).abs() > 25 || (r - b).abs() > 25
            })
            .count();
        assert!(
            colored_pixels > 500,
            "expected rich color emoji pixels, got only {}",
            colored_pixels
        );

        // Optional visual dump if ZIME_DUMP_EMOJI_BMP is set
        if let Ok(path) = std::env::var("ZIME_DUMP_EMOJI_BMP") {
            write_bmp(&path, px_w, px_h, &bgra);
        }
    }

    fn write_bmp(path: &str, w: u32, h: u32, bgra: &[u8]) {
        let img_size = w * h * 4;
        let file_size = 54 + img_size;
        let mut buf = Vec::with_capacity(file_size as usize);
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&file_size.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&54u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&(w as i32).to_le_bytes());
        buf.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&32u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&img_size.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(bgra);
        let _ = std::fs::write(path, buf);
    }
}
