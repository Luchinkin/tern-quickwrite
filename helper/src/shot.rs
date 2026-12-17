//! Screenshot of the window the user is talking about, sent to the model with the request.

use std::ffi::c_void;

use base64::Engine;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW,
    MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

/// Longest edge sent to the model; larger images are downscaled by the API anyway.
const MAX_EDGE: u32 = 1568;
const JPEG_QUALITY: u8 = 82;

/// Raw capture, top-down BGRA rows.
pub struct Shot {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

/// Captures what is on screen inside `target`'s bounds (clipped to its monitor). Call it
/// before the overlay shows so the overlay is not in the picture.
pub fn capture(target: isize) -> Option<Shot> {
    let h = target as HWND;
    if h.is_null() {
        return None;
    }
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        // The extended frame bounds exclude the invisible resize borders GetWindowRect includes.
        let dwm = DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if dwm != 0 && GetWindowRect(h, &mut r) == 0 {
            return None;
        }
        let mut monitor: MONITORINFO = std::mem::zeroed();
        monitor.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut monitor) != 0 {
            let m = monitor.rcMonitor;
            r = RECT {
                left: r.left.max(m.left),
                top: r.top.max(m.top),
                right: r.right.min(m.right),
                bottom: r.bottom.min(m.bottom),
            };
        }
        let (w, ht) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || ht <= 0 {
            return None;
        }

        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, ht);
        let previous = SelectObject(mem, bitmap);
        let copied = BitBlt(mem, 0, 0, w, ht, screen, r.left, r.top, SRCCOPY | CAPTUREBLT);
        // GetDIBits needs the bitmap deselected.
        SelectObject(mem, previous);

        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -ht; // top-down rows
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bgra = vec![0u8; w as usize * ht as usize * 4];
        let lines = GetDIBits(
            mem,
            bitmap,
            0,
            ht as u32,
            bgra.as_mut_ptr() as *mut c_void,
            &mut info,
            DIB_RGB_COLORS,
        );

        DeleteObject(bitmap);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        if copied == 0 || lines != ht {
            return None;
        }
        Some(Shot {
            width: w as u32,
            height: ht as u32,
            bgra,
        })
    }
}

impl Shot {
    /// Downscaled (area average) to MAX_EDGE, JPEG-encoded, base64.
    pub fn to_jpeg_base64(&self) -> Option<String> {
        let (w, h) = (self.width, self.height);
        let scale = (MAX_EDGE as f32 / w.max(h) as f32).min(1.0);
        let (nw, nh) = (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        );
        let mut rgb = Vec::with_capacity(nw as usize * nh as usize * 3);
        for oy in 0..nh {
            let y0 = oy * h / nh;
            let y1 = ((oy + 1) * h / nh).max(y0 + 1);
            for ox in 0..nw {
                let x0 = ox * w / nw;
                let x1 = ((ox + 1) * w / nw).max(x0 + 1);
                let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                for y in y0..y1 {
                    let row = &self.bgra[(y * w * 4) as usize..];
                    for x in x0..x1 {
                        let p = &row[(x * 4) as usize..];
                        b += p[0] as u32;
                        g += p[1] as u32;
                        r += p[2] as u32;
                    }
                }
                let n = (y1 - y0) * (x1 - x0);
                rgb.extend_from_slice(&[(r / n) as u8, (g / n) as u8, (b / n) as u8]);
            }
        }
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, JPEG_QUALITY)
            .encode(&rgb, nw as u16, nh as u16, jpeg_encoder::ColorType::Rgb)
            .ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode(jpeg))
    }
}
