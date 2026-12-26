//! Zero-polling Windows clipboard listener (`AddClipboardFormatListener` / `WM_CLIPBOARDUPDATE`)
//! supporting both Unicode text (`CF_UNICODETEXT`) and images (`CF_DIB` -> PNG persistence).

use std::io::Cursor;
use std::path::Path;
use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassExW,
    TranslateMessage, HWND_MESSAGE, MSG, WM_CLIPBOARDUPDATE, WNDCLASSEXW,
};
use zime_runtime::SharedRuntime;

const CF_DIB_ID: u32 = 8;
const CF_UNICODETEXT_ID: u32 = 13;
const MAX_DIB_BYTES: usize = 48 * 1024 * 1024;

static CLIPBOARD_RUNTIME: OnceLock<SharedRuntime> = OnceLock::new();

pub fn start_clipboard_listener(shared_runtime: SharedRuntime) {
    let _ = CLIPBOARD_RUNTIME.set(shared_runtime);
    std::thread::Builder::new()
        .name("zime-clipboard-listener".to_string())
        .spawn(|| unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else {
                return;
            };
            let class_name = w!("ZimeClipboardListenerClass");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(clipboard_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let Ok(hwnd) = CreateWindowExW(
                Default::default(),
                class_name,
                w!("ZIME Clipboard Listener"),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinst.into()),
                None,
            ) else {
                return;
            };
            if AddClipboardFormatListener(hwnd).is_err() {
                return;
            }
            capture_current_clipboard();

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        capture_current_clipboard();
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:016x}", hash)
}

fn capture_current_clipboard() {
    let Some(rt_arc) = CLIPBOARD_RUNTIME.get() else {
        return;
    };
    if let Some(text) = read_clipboard_unicode_text() {
        if let Ok(mut rt) = rt_arc.lock() {
            rt.push_clipboard_text(&text);
        }
        return;
    }
    if let Some((png_bytes, w, h, hash_hex)) = read_clipboard_image_as_png() {
        if let Ok(mut rt) = rt_arc.lock() {
            rt.push_clipboard_image(&png_bytes, w, h, &hash_hex);
        }
    }
}

fn read_clipboard_unicode_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT_ID).ok()?;
            let hglob = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglob) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 65_536 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglob);
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        })();
        let _ = CloseClipboard();
        result
    }
}

fn read_clipboard_image_as_png() -> Option<(Vec<u8>, u32, u32, String)> {
    let dib = unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let data = (|| -> Option<Vec<u8>> {
            let handle = GetClipboardData(CF_DIB_ID).ok()?;
            let hglob = HGLOBAL(handle.0);
            let sz = GlobalSize(hglob);
            if sz < 40 || sz > MAX_DIB_BYTES {
                return None;
            }
            let ptr = GlobalLock(hglob) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, sz).to_vec();
            let _ = GlobalUnlock(hglob);
            Some(bytes)
        })();
        let _ = CloseClipboard();
        data?
    };

    // Wrap CF_DIB inside a standard 14-byte BMP header so `image` crate decodes all bit depths.
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if header_size < 40 || dib.len() < header_size {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let colors_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
    let palette_bytes = if bit_count <= 8 {
        let count = if colors_used > 0 { colors_used } else { 1usize << bit_count };
        count * 4
    } else if compression == 3 && header_size == 40 {
        12
    } else {
        0
    };
    let pixel_offset = 14usize.saturating_add(header_size).saturating_add(palette_bytes);
    let file_size = 14usize.saturating_add(dib.len());
    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    bmp.extend_from_slice(&dib);

    let img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).ok()?;
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }
    let mut png_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .ok()?;
    let hash_hex = fnv1a_hex(&png_bytes);
    Some((png_bytes, w, h, hash_hex))
}

/// Write UTF-8 text into the Windows clipboard as `CF_UNICODETEXT`.
pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        OpenClipboard(None).map_err(|e| format!("无法打开剪切板: {}", e))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("清空剪切板失败: {}", e))?;
            let hglob = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| format!("分配剪切板内存失败: {}", e))?;
            let dst = GlobalLock(hglob) as *mut u16;
            if dst.is_null() {
                return Err("锁定剪切板内存失败".to_string());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hglob);
            SetClipboardData(CF_UNICODETEXT_ID, Some(HANDLE(hglob.0)))
                .map_err(|e| format!("写入剪切板失败: {}", e))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Write a persisted PNG image back into the Windows clipboard as a 32-bit bottom-up `CF_DIB`.
pub fn set_clipboard_image_from_png(path: &Path) -> Result<(), String> {
    let rgba = image::open(path)
        .map_err(|e| format!("读取剪切板图片失败: {}", e))?
        .to_rgba8();
    let w = rgba.width() as usize;
    let h = rgba.height() as usize;
    if w == 0 || h == 0 {
        return Err("无效图片尺寸".to_string());
    }
    let img_bytes = w * h * 4;
    let dib_len = 40 + img_bytes;
    let mut dib = Vec::with_capacity(dib_len);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(h as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(img_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0u32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let raw = rgba.as_raw();
    for y in (0..h).rev() {
        let row_start = y * w * 4;
        for x in 0..w {
            let p = row_start + x * 4;
            dib.push(raw[p + 2]); // B
            dib.push(raw[p + 1]); // G
            dib.push(raw[p]); // R
            dib.push(raw[p + 3]); // A
        }
    }

    unsafe {
        OpenClipboard(None).map_err(|e| format!("无法打开剪切板: {}", e))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("清空剪切板失败: {}", e))?;
            let hglob = GlobalAlloc(GMEM_MOVEABLE, dib.len())
                .map_err(|e| format!("分配剪切板内存失败: {}", e))?;
            let dst = GlobalLock(hglob) as *mut u8;
            if dst.is_null() {
                return Err("锁定剪切板内存失败".to_string());
            }
            std::ptr::copy_nonoverlapping(dib.as_ptr(), dst, dib.len());
            let _ = GlobalUnlock(hglob);
            SetClipboardData(CF_DIB_ID, Some(HANDLE(hglob.0)))
                .map_err(|e| format!("写入图片剪切板失败: {}", e))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}
