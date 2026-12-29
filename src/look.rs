//! Görünüm: renkler, yazılar ve çizim yardımcıları (Direct2D).

use std::ptr::null_mut;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

pub const BG: u32 = 0x0f1218;
pub const SIDE: u32 = 0x141924;
pub const CARD: u32 = 0x181e2b;
pub const LINE: u32 = 0x2a3244;
pub const HOVER: u32 = 0x232b3c;
pub const TEXT: u32 = 0xe9edf5;
pub const DIM: u32 = 0x98a3b8;
pub const ACCENT: u32 = 0x5dcaa5;
pub const DEEP: u32 = 0x0b3b30;
pub const SOFT: u32 = 0x9fe1cb;
pub const WARN: u32 = 0xefb04f;

/// 0xRRGGBB -> GDI'nin 0xBBGGRR sırası.
pub const fn gdi(c: u32) -> u32 {
    (c & 0xff) << 16 | (c & 0xff00) | c >> 16
}

pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    [16, 8, 0].iter().fold(0, |o, s| {
        let (x, y) = ((a >> s & 0xff) as f32, (b >> s & 0xff) as f32);
        o | ((x + (y - x) * t.clamp(0.0, 1.0)).round() as u32) << s
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub const fn r(x: f32, y: f32, w: f32, h: f32) -> R {
    R { x, y, w, h }
}

impl R {
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
    pub fn inset(&self, d: f32) -> R {
        r(self.x + d, self.y + d, self.w - 2.0 * d, self.h - 2.0 * d)
    }
    fn d2(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
}

#[derive(Clone, Copy)]
pub enum Font {
    Title,
    Bold,
    Body,
    Small,
    Icon,
    Big,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub struct Canvas {
    pub rt: ID2D1HwndRenderTarget,
    brush: ID2D1SolidColorBrush,
    fonts: Vec<IDWriteTextFormat>,
    /// Sayfa geçişinde her şeyin birlikte belirmesi için.
    pub alpha: f32,
}

impl Canvas {
    pub fn new(hwnd: isize, w: u32, h: u32, dpi: f32) -> Result<Canvas> {
        unsafe {
            let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: HWND(hwnd as _),
                pixelSize: D2D_SIZE_U { width: w.max(1), height: h.max(1) },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = f.CreateHwndRenderTarget(&props, &hp)?;
            let brush = rt.CreateSolidColorBrush(&color(TEXT, 1.0), None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let make = |family: PCWSTR, weight, size| -> Result<IDWriteTextFormat> {
                let t = dw.CreateTextFormat(
                    family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("tr-TR"),
                )?;
                t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
                t.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&t)?)?;
                Ok(t)
            };
            let (ui, icons) = (w!("Segoe UI Variable Text"), w!("Segoe Fluent Icons"));
            let fonts = vec![
                make(w!("Segoe UI Variable Display"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 24.0)?,
                make(ui, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0)?,
                make(ui, DWRITE_FONT_WEIGHT_NORMAL, 14.0)?,
                make(ui, DWRITE_FONT_WEIGHT_NORMAL, 12.0)?,
                make(icons, DWRITE_FONT_WEIGHT_NORMAL, 17.0)?,
                make(icons, DWRITE_FONT_WEIGHT_NORMAL, 30.0)?,
            ];
            Ok(Canvas { rt, brush, fonts, alpha: 1.0 })
        }
    }

    fn ink(&self, c: u32, a: f32) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&color(c, a * self.alpha)) };
        &self.brush
    }

    pub fn fill(&self, b: R, radius: f32, c: u32) {
        self.fill_a(b, radius, c, 1.0)
    }

    pub fn fill_a(&self, b: R, radius: f32, c: u32, a: f32) {
        let q = D2D1_ROUNDED_RECT { rect: b.d2(), radiusX: radius, radiusY: radius };
        unsafe { self.rt.FillRoundedRectangle(&q, self.ink(c, a)) };
    }

    pub fn stroke(&self, b: R, radius: f32, c: u32, width: f32) {
        let q = D2D1_ROUNDED_RECT { rect: b.inset(width / 2.0).d2(), radiusX: radius, radiusY: radius };
        unsafe { self.rt.DrawRoundedRectangle(&q, self.ink(c, 1.0), width, None) };
    }

    pub fn card(&self, b: R) {
        self.fill(b, 12.0, CARD);
        self.stroke(b, 12.0, LINE, 1.0);
    }

    pub fn text(&self, s: &str, b: R, f: Font, c: u32, al: Align) {
        let t: Vec<u16> = s.encode_utf16().collect();
        let f = &self.fonts[f as usize];
        unsafe {
            let _ = f.SetTextAlignment(match al {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let o = D2D1_DRAW_TEXT_OPTIONS_CLIP;
            self.rt.DrawText(&t, f, &b.d2(), self.ink(c, 1.0), o, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    pub fn icon(&self, glyph: char, b: R, f: Font, c: u32) {
        self.text(&glyph.to_string(), b, f, c, Align::Center);
    }

    pub fn clip(&self, b: R, draw: impl FnOnce()) {
        unsafe { self.rt.PushAxisAlignedClip(&b.d2(), D2D1_ANTIALIAS_MODE_ALIASED) };
        draw();
        unsafe { self.rt.PopAxisAlignedClip() };
    }
}

fn color(c: u32, a: f32) -> D2D1_COLOR_F {
    let f = |s: u32| (c >> s & 0xff) as f32 / 255.0;
    D2D1_COLOR_F { r: f(16), g: f(8), b: f(0), a }
}

/// Yuvarlak köşeli dikdörtgene uzaklık; içeride eksi.
fn round_box(x: f32, y: f32, b: R, rad: f32) -> f32 {
    let dx = (x - b.x - b.w / 2.0).abs() - b.w / 2.0 + rad;
    let dy = (y - b.y - b.h / 2.0).abs() - b.h / 2.0 + rad;
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad
}

/// Yanyana simgesi: yeşil zeminde birbirine bağlı iki ekran.
fn icon_pixels(n: usize, on: bool) -> Vec<u32> {
    let k = 32.0 / n as f32;
    let shapes = [r(5.0, 9.0, 9.0, 14.0), r(18.0, 9.0, 9.0, 14.0), r(13.0, 14.5, 6.0, 3.0)];
    let mut v = Vec::with_capacity(n * n);
    for i in 0..n * n {
        let (x, y) = (((i % n) as f32 + 0.5) * k, ((i / n) as f32 + 0.5) * k);
        let cover = |d: f32| (0.5 - d / k).clamp(0.0, 1.0);
        let back = cover(round_box(x, y, r(0.0, 0.0, 32.0, 32.0), 8.0));
        let front = shapes.iter().map(|s| cover(round_box(x, y, *s, 1.5))).fold(0.0, f32::max);
        let c = mix(if on { ACCENT } else { 0x5b6578 }, 0x07251e, front);
        // Windows önceden çarpılmış renk bekler.
        v.push(mix(0, c, back) | ((back * 255.0).round() as u32) << 24);
    }
    v
}

pub fn make_icon(n: i32, on: bool) -> HICON {
    unsafe {
        let mut h: BITMAPINFO = std::mem::zeroed();
        h.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        h.bmiHeader.biWidth = n;
        h.bmiHeader.biHeight = -n;
        h.bmiHeader.biPlanes = 1;
        h.bmiHeader.biBitCount = 32;
        let mut bits = null_mut();
        let bmp = CreateDIBSection(null_mut(), &h, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            return null_mut();
        }
        let px = icon_pixels(n as usize, on);
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask = CreateBitmap(n, n, 1, 1, vec![0u8; (n * n) as usize].as_ptr() as *const _);
        let i = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: bmp };
        let icon = CreateIconIndirect(&i);
        DeleteObject(bmp);
        DeleteObject(mask);
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_and_icon() {
        assert_eq!(gdi(0x112233), 0x332211);
        assert_eq!((mix(0, 0xffffff, 0.0), mix(0, 0xffffff, 1.0)), (0, 0xffffff));
        let p = icon_pixels(32, true);
        assert_eq!(p[0] >> 24, 0, "köşe saydam");
        assert_eq!(p[2 * 32 + 16], ACCENT | 0xff00_0000, "zemin yeşil");
    }
}
