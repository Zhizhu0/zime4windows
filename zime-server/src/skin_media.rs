use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read, Write};
use std::path::Path;

use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageFormat};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1Brush, ID2D1DeviceContext, ID2D1LinearGradientBrush,
    ID2D1RadialGradientBrush, D2D1_BITMAP_PROPERTIES1, D2D1_BUFFER_PRECISION_8BPC_UNORM,
    D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT, D2D1_COLOR_SPACE_SRGB, D2D1_EXTEND_MODE_CLAMP,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_numerics::Vector2;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};
use zime_runtime::skin::{
    parse_color_rgba, resolve_token_str, BackgroundDef, BorderDef, FontStyle, GradientDef,
    RadiusDef, ShadowDef, SkinPackage, SkinTokens,
};

#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra_premul: Vec<u8>,
    pub delay_ms: u64,
}

#[derive(Clone)]
pub struct DecodedMedia {
    pub frames: Vec<DecodedFrame>,
    pub total_duration_ms: u64,
}

impl DecodedMedia {
    pub fn frame_at(&self, time_ms: u64) -> &DecodedFrame {
        if self.frames.len() <= 1 || self.total_duration_ms == 0 {
            return &self.frames[0];
        }
        let mut t = time_ms % self.total_duration_ms;
        for f in &self.frames {
            if t < f.delay_ms.max(16) {
                return f;
            }
            t -= f.delay_ms.max(16);
        }
        self.frames.last().unwrap()
    }
}

pub struct MediaCache {
    image_cache: HashMap<String, DecodedMedia>,
    svg_cache: HashMap<u64, DecodedFrame>,
    font_cache: HashMap<String, IDWriteTextFormat>,
    svg_text_cache: HashMap<String, String>,
    fontdb: std::sync::Arc<resvg::usvg::fontdb::Database>,
}

impl MediaCache {
    pub fn new() -> Self {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        Self {
            image_cache: HashMap::new(),
            svg_cache: HashMap::new(),
            font_cache: HashMap::new(),
            svg_text_cache: HashMap::new(),
            fontdb: std::sync::Arc::new(db),
        }
    }

    pub fn clear(&mut self) {
        self.image_cache.clear();
        self.svg_cache.clear();
        self.font_cache.clear();
        self.svg_text_cache.clear();
    }

    pub fn load_svg_file(&mut self, full_path: &Path) -> Option<String> {
        let key = full_path.to_string_lossy().to_string();
        if let Some(s) = self.svg_text_cache.get(&key) {
            return Some(s.clone());
        }
        let s = fs::read_to_string(full_path).ok()?;
        if self.svg_text_cache.len() > 64 {
            self.svg_text_cache.clear();
        }
        self.svg_text_cache.insert(key, s.clone());
        Some(s)
    }

    pub fn get_or_decode_image(&mut self, full_path: &Path) -> Option<&DecodedMedia> {
        let key = full_path.to_string_lossy().to_string();
        if !self.image_cache.contains_key(&key) {
            let decoded = decode_image_or_anim(full_path)?;
            if self.image_cache.len() > 48 {
                self.image_cache.clear();
            }
            self.image_cache.insert(key.clone(), decoded);
        }
        self.image_cache.get(&key)
    }

    pub fn rasterize_svg(
        &mut self,
        svg_xml: &str,
        target_w: u32,
        target_h: u32,
    ) -> Option<&DecodedFrame> {
        let tw = target_w.clamp(1, 2048);
        let th = target_h.clamp(1, 2048);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        svg_xml.hash(&mut h);
        tw.hash(&mut h);
        th.hash(&mut h);
        let key = h.finish();

        if !self.svg_cache.contains_key(&key) {
            let frame = rasterize_svg_inner(svg_xml, tw, th, self.fontdb.clone())?;
            if self.svg_cache.len() > 128 {
                self.svg_cache.clear();
            }
            self.svg_cache.insert(key, frame);
        }
        self.svg_cache.get(&key)
    }

    pub fn get_text_format(
        &mut self,
        dwrite: &IDWriteFactory,
        font: &FontStyle,
        tokens: &SkinTokens,
        default_size: f32,
        default_weight: u32,
        default_align: &str,
    ) -> Option<IDWriteTextFormat> {
        let family_raw = font
            .family
            .as_deref()
            .unwrap_or("Microsoft YaHei UI");
        let family = resolve_token_str(family_raw, tokens);
        let family = if family.trim().is_empty() {
            "Microsoft YaHei UI".to_string()
        } else {
            family
        };
        let size = font.size.unwrap_or(default_size).max(6.0);
        let weight = font.weight.unwrap_or(default_weight).clamp(100, 900);
        let italic = font.italic.unwrap_or(false);
        let align = font.align.as_deref().unwrap_or(default_align);

        let key = format!(
            "{}|{:.2}|{}|{}|{}",
            family, size, weight, italic as u8, align
        );
        if let Some(fmt) = self.font_cache.get(&key) {
            return Some(fmt.clone());
        }
        let fmt = create_dwrite_format(dwrite, &family, size, weight, italic, align)?;
        if self.font_cache.len() > 128 {
            self.font_cache.clear();
        }
        self.font_cache.insert(key, fmt.clone());
        Some(fmt)
    }
}

fn create_dwrite_format(
    dwrite: &IDWriteFactory,
    family: &str,
    size: f32,
    weight: u32,
    italic: bool,
    align: &str,
) -> Option<IDWriteTextFormat> {
    let mut fam_w: Vec<u16> = family.encode_utf16().chain(Some(0)).collect();
    let locale_w: Vec<u16> = "zh-CN".encode_utf16().chain(Some(0)).collect();
    let style = if italic {
        DWRITE_FONT_STYLE_ITALIC
    } else {
        DWRITE_FONT_STYLE_NORMAL
    };
    unsafe {
        let fmt = dwrite
            .CreateTextFormat(
                PCWSTR(fam_w.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT(weight as i32),
                style,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                PCWSTR(locale_w.as_ptr()),
            )
            .or_else(|_| {
                fam_w = "Microsoft YaHei UI".encode_utf16().chain(Some(0)).collect();
                dwrite.CreateTextFormat(
                    PCWSTR(fam_w.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT(weight as i32),
                    style,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    PCWSTR(locale_w.as_ptr()),
                )
            })
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetTextAlignment(match align {
            "center" => DWRITE_TEXT_ALIGNMENT_CENTER,
            "right" => DWRITE_TEXT_ALIGNMENT_TRAILING,
            _ => DWRITE_TEXT_ALIGNMENT_LEADING,
        });
        Some(fmt)
    }
}

fn rasterize_svg_inner(
    svg_xml: &str,
    target_w: u32,
    target_h: u32,
    fontdb: std::sync::Arc<resvg::usvg::fontdb::Database>,
) -> Option<DecodedFrame> {
    let mut opts = resvg::usvg::Options::default();
    opts.fontdb = fontdb;
    let tree = resvg::usvg::Tree::from_str(svg_xml, &opts).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_w, target_h)?;
    let size = tree.size();
    let sx = target_w as f32 / size.width().max(1.0);
    let sy = target_h as f32 / size.height().max(1.0);
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia produces premultiplied RGBA; convert to premultiplied BGRA for Direct2D.
    let mut bgra = pixmap.take();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some(DecodedFrame {
        width: target_w,
        height: target_h,
        bgra_premul: bgra,
        delay_ms: 0,
    })
}

fn rgba_straight_to_bgra_premul(rgba: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; rgba.len()];
    for (dst, src) in out.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        let a = src[3] as f32 / 255.0;
        dst[0] = (src[2] as f32 * a).round() as u8;
        dst[1] = (src[1] as f32 * a).round() as u8;
        dst[2] = (src[0] as f32 * a).round() as u8;
        dst[3] = src[3];
    }
    out
}

fn decode_image_or_anim(path: &Path) -> Option<DecodedMedia> {
    let bytes = fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ext == "gif" {
        if let Ok(dec) = GifDecoder::new(Cursor::new(&bytes)) {
            if let Ok(raw_frames) = dec.into_frames().collect_frames() {
                if !raw_frames.is_empty() {
                    let mut frames = Vec::with_capacity(raw_frames.len());
                    let mut total = 0u64;
                    for f in raw_frames {
                        let (num, den) = f.delay().numer_denom_ms();
                        let delay_ms = (num as u64 / den.max(1) as u64).max(20);
                        let buf = f.into_buffer();
                        let (w, h) = buf.dimensions();
                        total += delay_ms;
                        frames.push(DecodedFrame {
                            width: w,
                            height: h,
                            bgra_premul: rgba_straight_to_bgra_premul(buf.as_raw()),
                            delay_ms,
                        });
                    }
                    return Some(DecodedMedia {
                        frames,
                        total_duration_ms: total,
                    });
                }
            }
        }
    }

    let img: DynamicImage = image::load_from_memory(&bytes).ok()?;
    let (w, h) = img.dimensions();
    let rgba = img.to_rgba8();
    Some(DecodedMedia {
        frames: vec![DecodedFrame {
            width: w,
            height: h,
            bgra_premul: rgba_straight_to_bgra_premul(rgba.as_raw()),
            delay_ms: 0,
        }],
        total_duration_ms: 0,
    })
}

pub fn upload_bgra_bitmap(
    dc: &ID2D1DeviceContext,
    frame: &DecodedFrame,
) -> Option<ID2D1Bitmap1> {
    unsafe {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let sz = D2D_SIZE_U {
            width: frame.width,
            height: frame.height,
        };
        let pitch = frame.width * 4;
        dc.CreateBitmap(sz, Some(frame.bgra_premul.as_ptr() as *const _), pitch, &props)
            .ok()
    }
}

pub fn resolve_d2d_color(raw: &str, tokens: &SkinTokens, fallback: [f32; 4]) -> D2D1_COLOR_F {
    let resolved = resolve_token_str(raw, tokens);
    let c = parse_color_rgba(&resolved).unwrap_or(fallback);
    D2D1_COLOR_F {
        r: c[0],
        g: c[1],
        b: c[2],
        a: c[3],
    }
}

pub fn draw_shadows(
    dc: &ID2D1DeviceContext,
    rect: &D2D_RECT_F,
    radius: f32,
    shadows: &[ShadowDef],
    tokens: &SkinTokens,
) {
    unsafe {
        for sh in shadows {
            let base = resolve_d2d_color(&sh.color, tokens, [0.03, 0.05, 0.09, 0.08]);
            let layers = sh.layers.unwrap_or(3).clamp(1, 6);
            for layer in (1..=layers).rev() {
                let spread = layer as f32 * sh.spread.max(1.5);
                let y_off = layer as f32 * sh.y.max(0.5);
                let alpha = base.a / (layer as f32 * 0.65);
                let col = D2D1_COLOR_F {
                    r: base.r,
                    g: base.g,
                    b: base.b,
                    a: alpha.clamp(0.0, 1.0),
                };
                if let Ok(b) = dc.CreateSolidColorBrush(&col, None) {
                    let rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: rect.left + sh.x - spread * 0.5,
                            top: rect.top + y_off - spread * 0.3,
                            right: rect.right + sh.x + spread * 0.5,
                            bottom: rect.bottom + y_off + spread * 0.7,
                        },
                        radiusX: radius + spread * 0.3,
                        radiusY: radius + spread * 0.3,
                    };
                    dc.FillRoundedRectangle(&rr, &b);
                }
            }
        }
    }
}

pub fn create_bg_brush(
    dc: &ID2D1DeviceContext,
    rect: &D2D_RECT_F,
    bg: &BackgroundDef,
    tokens: &SkinTokens,
    opacity: f32,
) -> Option<ID2D1Brush> {
    unsafe {
        match bg {
            BackgroundDef::Solid(s) => {
                let mut c = resolve_d2d_color(s, tokens, [0.0, 0.0, 0.0, 0.0]);
                c.a *= opacity.clamp(0.0, 1.0);
                if c.a <= 0.001 {
                    return None;
                }
                dc.CreateSolidColorBrush(&c, None).ok().map(|b| b.cast().ok()).flatten()
            }
            BackgroundDef::Gradient(g) => create_gradient_brush(dc, rect, g, tokens, opacity),
            BackgroundDef::Image(_) => None,
        }
    }
}

fn create_gradient_brush(
    dc: &ID2D1DeviceContext,
    rect: &D2D_RECT_F,
    grad: &GradientDef,
    tokens: &SkinTokens,
    opacity: f32,
) -> Option<ID2D1Brush> {
    if grad.stops.is_empty() {
        return None;
    }
    let stops: Vec<D2D1_GRADIENT_STOP> = grad
        .stops
        .iter()
        .map(|s| {
            let mut c = resolve_d2d_color(&s.color, tokens, [1.0, 1.0, 1.0, 1.0]);
            c.a *= opacity.clamp(0.0, 1.0);
            D2D1_GRADIENT_STOP {
                position: s.offset.clamp(0.0, 1.0),
                color: c,
            }
        })
        .collect();
    unsafe {
        let stop_col = dc
            .CreateGradientStopCollection(
                &stops,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_BUFFER_PRECISION_8BPC_UNORM,
                D2D1_EXTEND_MODE_CLAMP,
                D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
            )
            .ok()?;
        let w = (rect.right - rect.left).max(1.0);
        let h = (rect.bottom - rect.top).max(1.0);
        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;

        if grad.kind == "radial" {
            let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                center: Vector2 { X: cx, Y: cy },
                gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
                radiusX: w * 0.5,
                radiusY: h * 0.5,
            };
            let brush: ID2D1RadialGradientBrush =
                dc.CreateRadialGradientBrush(&props, None, &stop_col).ok()?;
            brush.cast().ok()
        } else {
            let rad = grad.angle.to_radians();
            let dx = rad.cos() * w * 0.5;
            let dy = rad.sin() * h * 0.5;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 { X: cx - dx, Y: cy - dy },
                endPoint: Vector2 { X: cx + dx, Y: cy + dy },
            };
            let brush: ID2D1LinearGradientBrush =
                dc.CreateLinearGradientBrush(&props, None, &stop_col).ok()?;
            brush.cast().ok()
        }
    }
}

pub fn draw_border(
    dc: &ID2D1DeviceContext,
    rect: &D2D_RECT_F,
    radius: Option<RadiusDef>,
    border: &BorderDef,
    tokens: &SkinTokens,
    opacity: f32,
) {
    if border.width <= 0.0 {
        return;
    }
    let mut c = resolve_d2d_color(&border.color, tokens, [0.0, 0.0, 0.0, 0.1]);
    c.a *= opacity.clamp(0.0, 1.0);
    if c.a <= 0.001 {
        return;
    }
    let r = radius.map(|v| v.max_radius()).unwrap_or(0.0);
    unsafe {
        if let Ok(b) = dc.CreateSolidColorBrush(&c, None) {
            let rr = D2D1_ROUNDED_RECT {
                rect: *rect,
                radiusX: r,
                radiusY: r,
            };
            dc.DrawRoundedRectangle(&rr, &b, border.width, None);
        }
    }
}

/// Encode premultiplied BGRA8 pixels to standard PNG bytes (for `/api/skin/preview`).
pub fn bgra_premul_to_png(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
        let a = src[3];
        if a == 0 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
        } else if a == 255 {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        } else {
            let inv = 255.0 / a as f32;
            dst[0] = (src[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            dst[1] = (src[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            dst[2] = (src[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            dst[3] = a;
        }
    }
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "构造 preview RgbaImage 失败".to_string())?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| format!("PNG 编码失败: {}", e))?;
    Ok(out.into_inner())
}

/// Import a `.zskin` zip package safely into `skins_root/<id>/` and return its skin ID.
pub fn import_zskin_zip(zip_path: &Path, skins_root: &Path) -> Result<String, String> {
    let file = File::open(zip_path).map_err(|e| format!("无法打开皮肤包: {}", e))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("皮肤包 ZIP 无效: {}", e))?;

    // Locate skin.json (either at root or inside a single top-level folder)
    let mut skin_json_entry: Option<String> = None;
    for i in 0..archive.len() {
        let f = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = f.name().replace('\\', "/");
        if name == "skin.json" || (name.ends_with("/skin.json") && name.matches('/').count() == 1) {
            skin_json_entry = Some(name);
            break;
        }
    }
    let entry_name = skin_json_entry.ok_or_else(|| "皮肤包中缺少 skin.json".to_string())?;
    let prefix = entry_name
        .strip_suffix("skin.json")
        .unwrap_or("")
        .to_string();

    let skin_text = {
        let mut f = archive.by_name(&entry_name).map_err(|e| e.to_string())?;
        let mut s = String::new();
        f.read_to_string(&mut s).map_err(|e| e.to_string())?;
        s
    };
    let pkg: SkinPackage =
        serde_json::from_str(&skin_text).map_err(|e| format!("skin.json 解析失败: {}", e))?;
    let report = pkg.validate();
    if !report.valid {
        return Err(format!("皮肤包校验失败: {}", report.errors.join("；")));
    }

    let dest_dir = skins_root.join(&pkg.id);
    if dest_dir.exists() {
        let _ = fs::remove_dir_all(&dest_dir);
    }
    fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;

    for i in 0..archive.len() {
        let mut f = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = f.name().replace('\\', "/");
        let rel = if prefix.is_empty() {
            name.as_str()
        } else {
            match name.strip_prefix(&prefix) {
                Some(r) => r,
                None => continue,
            }
        };
        if rel.is_empty() || rel.contains("..") || rel.starts_with('/') {
            continue;
        }
        let target = dest_dir.join(rel);
        if f.is_dir() || rel.ends_with('/') {
            let _ = fs::create_dir_all(&target);
            continue;
        }
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut out_f = File::create(&target).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, &mut out_f).map_err(|e| e.to_string())?;
    }

    Ok(pkg.id)
}

/// Export a skin package directory (or embedded fallback) into a `.zskin` zip file.
pub fn export_zskin_zip(
    pkg: &SkinPackage,
    skin_dir: Option<&Path>,
    out_path: &Path,
) -> Result<(), String> {
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = File::create(out_path).map_err(|e| format!("创建导出文件失败: {}", e))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let json_bytes = serde_json::to_vec_pretty(pkg).map_err(|e| e.to_string())?;
    zip.start_file("skin.json", opts).map_err(|e| e.to_string())?;
    zip.write_all(&json_bytes).map_err(|e| e.to_string())?;

    if let Some(dir) = skin_dir {
        for sub in ["assets", "widgets"] {
            let sub_dir = dir.join(sub);
            if sub_dir.is_dir() {
                add_dir_to_zip(&mut zip, dir, &sub_dir, opts)?;
            }
        }
        let preview = dir.join("preview.png");
        if preview.is_file() {
            let bytes = fs::read(&preview).map_err(|e| e.to_string())?;
            zip.start_file("preview.png", opts).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
    }
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn add_dir_to_zip(
    zip: &mut ZipWriter<File>,
    root: &Path,
    dir: &Path,
    opts: SimpleFileOptions,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        if p.is_dir() {
            add_dir_to_zip(zip, root, &p, opts)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&p).map_err(|e| e.to_string())?;
            zip.start_file(rel, opts).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
