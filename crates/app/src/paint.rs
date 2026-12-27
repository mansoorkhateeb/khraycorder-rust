//! Drawing for the main window: colours, fonts and the few shapes it uses.
//! GDI for text, GDI+ for smooth edges, both on the CPU: nothing here
//! touches the GPU, and nothing is drawn unless Windows asks for a repaint.

use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, FillRect, SelectObject, SetBkMode, SetTextColor,
    DRAW_TEXT_FORMAT, HBRUSH, HDC, HFONT, SRCCOPY, TRANSPARENT,
};
use windows::Win32::Graphics::GdiPlus::*;
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};

// Colours, 0xRRGGBB. All taken from the logo: its violet-black plate, and
// the magenta-to-violet sweep, which only the record button gets.
pub const INK: u32 = 0x17_12_22;
pub const RAIL: u32 = 0x10_0C_19;
pub const FIELD: u32 = 0x26_1E_38;
pub const FIELD_HOT: u32 = 0x33_29_4A;
pub const LINE: u32 = 0x43_37_5F;
pub const TEXT: u32 = 0xF2_EE_FA;
pub const MUTED: u32 = 0xAE_A4_C6;
pub const DISABLED: u32 = 0x6E_64_86;
pub const MAGENTA: u32 = 0xD8_1B_7A;
pub const VIOLET: u32 = 0x7A_2B_F0;
pub const FOCUS: u32 = 0xC2_9B_FF;

pub fn colorref(rgb: u32) -> COLORREF {
    COLORREF((rgb & 0xFF) << 16 | (rgb & 0xFF00) | rgb >> 16)
}

fn argb(rgb: u32) -> u32 {
    0xFF00_0000 | rgb
}

/// Mixes `t` percent of `b` into `a`.
pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let channel = |shift: u32| {
        let (x, y) = (a >> shift & 0xFF, b >> shift & 0xFF);
        ((x * (100 - t) + y * t) / 100) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// Fonts and brushes of one window; freed when dropped.
pub struct Theme {
    pub dpi: u32,
    pub normal: HFONT,
    pub small: HFONT,
    pub bold: HFONT,
    pub title: HFONT,
    pub timer: HFONT,
    pub ink: HBRUSH,
    pub field: HBRUSH,
}

impl Theme {
    pub fn new(dpi: u32) -> Self {
        // SAFETY: plain object creation; freed in Drop.
        let brush = |c| unsafe { CreateSolidBrush(colorref(c)) };
        Self {
            dpi,
            normal: font(dpi, 14, 400),
            small: font(dpi, 12, 400),
            bold: font(dpi, 14, 600),
            title: font(dpi, 22, 600),
            timer: font(dpi, 38, 350),
            ink: brush(INK),
            field: brush(FIELD),
        }
    }

    /// 96-DPI units to pixels.
    pub fn px(&self, v: i32) -> i32 {
        v * self.dpi as i32 / 96
    }
}

impl Drop for Theme {
    fn drop(&mut self) {
        // SAFETY: objects created in `new`, each freed once.
        unsafe {
            for f in [self.normal, self.small, self.bold, self.title, self.timer] {
                let _ = DeleteObject(f);
            }
            let _ = DeleteObject(self.ink);
            let _ = DeleteObject(self.field);
        }
    }
}

/// The system's message font family at `size` (96-DPI pixels) and `weight`.
fn font(dpi: u32, size: i32, weight: i32) -> HFONT {
    let mut ncm = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: ncm has cbSize set and lives for the call.
    unsafe {
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some((&mut ncm as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        );
        let f = &mut ncm.lfMessageFont;
        f.lfHeight = -(size * dpi as i32 / 96);
        f.lfWeight = weight;
        CreateFontIndirectW(f)
    }
}

/// Asks Windows for a dark title bar (Windows 10 2004 and later).
pub fn dark_title_bar(hwnd: HWND) {
    const DWMWA_USE_IMMERSIVE_DARK_MODE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(20);
    let on = 1i32;
    // SAFETY: valid window; the value lives for the call. Older versions
    // refuse the attribute, which only leaves the title bar light.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&on as *const i32).cast(),
            4,
        )
    };
}

/// Draws through an off-screen bitmap, so repaints don't flicker.
pub fn buffered(target: HDC, rc: RECT, draw: impl FnOnce(HDC)) {
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    // SAFETY: valid target DC; every object is released before returning.
    unsafe {
        let dc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, w.max(1), h.max(1));
        let old = SelectObject(dc, bitmap);
        let _ = windows::Win32::Graphics::Gdi::SetViewportOrgEx(dc, -rc.left, -rc.top, None);
        draw(dc);
        let _ = windows::Win32::Graphics::Gdi::SetViewportOrgEx(dc, 0, 0, None);
        let _ = BitBlt(target, rc.left, rc.top, w, h, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(dc);
    }
}

pub fn fill(dc: HDC, rc: RECT, color: u32) {
    // SAFETY: valid DC; the brush is freed after use.
    unsafe {
        let brush = CreateSolidBrush(colorref(color));
        FillRect(dc, &rc, brush);
        let _ = DeleteObject(brush);
    }
}

pub fn text(dc: HDC, s: &str, mut rc: RECT, font: HFONT, color: u32, format: DRAW_TEXT_FORMAT) {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    // SAFETY: valid DC and font; the buffer and rect live for the call.
    unsafe {
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, colorref(color));
        DrawTextW(dc, &mut wide, &mut rc, format);
        SelectObject(dc, old);
    }
}

#[derive(Clone, Copy)]
pub enum Fill {
    Solid(u32),
    /// Left to right.
    Sweep(u32, u32),
}

/// GDI+ started once for the process (it has no per-window state).
fn gdiplus() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        let mut token = 0usize;
        // SAFETY: valid in and out pointers; never shut down (process lifetime).
        unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) == Status(0) }
    })
}

/// Builds a path with `build`, then fills and/or outlines it, smoothed.
fn shape(
    dc: HDC,
    bounds: RECT,
    paint: Option<Fill>,
    outline: Option<u32>,
    build: impl FnOnce(*mut GpPath),
) {
    if !gdiplus() {
        if let Some(Fill::Solid(c) | Fill::Sweep(c, _)) = paint {
            fill(dc, bounds, c);
        }
        return;
    }
    // SAFETY: every GDI+ object is created here, null-checked by GDI+ itself
    // (calls on null return an error status) and deleted once.
    unsafe {
        let mut g = std::ptr::null_mut();
        GdipCreateFromHDC(dc, &mut g);
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        let mut path = std::ptr::null_mut();
        GdipCreatePath(FillModeAlternate, &mut path);
        build(path);
        match paint {
            Some(Fill::Solid(c)) => {
                let mut b = std::ptr::null_mut();
                GdipCreateSolidFill(argb(c), &mut b);
                GdipFillPath(g, b.cast(), path);
                GdipDeleteBrush(b.cast());
            }
            Some(Fill::Sweep(a, z)) => {
                let from = Point {
                    X: bounds.left - 1,
                    Y: 0,
                };
                let to = Point {
                    X: bounds.right + 1,
                    Y: 0,
                };
                let mut b = std::ptr::null_mut();
                GdipCreateLineBrushI(&from, &to, argb(a), argb(z), WrapModeTileFlipXY, &mut b);
                GdipFillPath(g, b.cast(), path);
                GdipDeleteBrush(b.cast());
            }
            None => {}
        }
        if let Some(c) = outline {
            let mut pen = std::ptr::null_mut();
            GdipCreatePen1(argb(c), 1.0, UnitPixel, &mut pen);
            GdipDrawPath(g, pen, path);
            GdipDeletePen(pen);
        }
        GdipDeletePath(path);
        GdipDeleteGraphics(g);
    }
}

pub fn round_rect(dc: HDC, rc: RECT, radius: i32, paint: Option<Fill>, outline: Option<u32>) {
    let (x, y) = (rc.left, rc.top);
    // Outlines are drawn on the pixel centre: keep the last one inside.
    let (w, h) = (rc.right - rc.left - 1, rc.bottom - rc.top - 1);
    let d = (radius * 2).min(w).min(h).max(1);
    shape(dc, rc, paint, outline, |p| {
        // SAFETY: valid path; plain geometry.
        unsafe {
            GdipAddPathArcI(p, x, y, d, d, 180.0, 90.0);
            GdipAddPathArcI(p, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArcI(p, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArcI(p, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(p);
        }
    });
}

/// The logo's cut: a bar whose right end is sliced at an angle, then the
/// offcut beside it, one colour sweep across both.
pub fn slashed_bar(dc: HDC, rc: RECT, radius: i32, unit: i32, paint: Fill, outline: Option<u32>) {
    let (l, t, r, b) = (rc.left, rc.top, rc.right - 1, rc.bottom - 1);
    let (lean, gap, offcut) = (14 * unit / 8, unit * 5 / 8, unit * 10 / 8);
    let d = radius * 2;
    let cut = r - offcut - gap;
    shape(dc, rc, Some(paint), outline, |p| {
        // SAFETY: valid path; the points live for the call.
        unsafe {
            GdipAddPathArcI(p, l, t, d, d, 180.0, 90.0);
            GdipAddPathLineI(p, l + d, t, cut, t);
            GdipAddPathLineI(p, cut, t, cut - lean, b);
            GdipAddPathArcI(p, l, b - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(p);
            let points = [
                (r - offcut, t),
                (r, t),
                (r - lean, b),
                (r - offcut - lean, b),
            ]
            .map(|(x, y)| Point { X: x, Y: y });
            GdipAddPathPolygonI(p, points.as_ptr(), 4);
        }
    });
}

/// A small leaning mark: the current page in the rail.
pub fn slash_mark(dc: HDC, rc: RECT, paint: Fill) {
    let lean = (rc.bottom - rc.top) / 3;
    shape(dc, rc, Some(paint), None, |p| {
        let points = [
            (rc.left + lean, rc.top),
            (rc.right, rc.top),
            (rc.right - lean, rc.bottom),
            (rc.left, rc.bottom),
        ]
        .map(|(x, y)| Point { X: x, Y: y });
        // SAFETY: valid path; the points live for the call.
        unsafe { GdipAddPathPolygonI(p, points.as_ptr(), 4) };
    });
}

/// A switch: a pill with a knob, right side = on.
pub fn switch(dc: HDC, rc: RECT, on: bool, hot: bool) {
    let h = rc.bottom - rc.top;
    let track = match (on, hot) {
        (true, false) => VIOLET,
        (true, true) => mix(VIOLET, TEXT, 15),
        (false, false) => FIELD,
        (false, true) => FIELD_HOT,
    };
    round_rect(
        dc,
        rc,
        h / 2,
        Some(Fill::Solid(track)),
        (!on).then_some(DISABLED),
    );
    let inset = h / 5;
    let size = h - inset * 2;
    let left = if on {
        rc.right - inset - size
    } else {
        rc.left + inset
    };
    let knob = RECT {
        left,
        top: rc.top + inset,
        right: left + size,
        bottom: rc.top + inset + size,
    };
    round_rect(
        dc,
        knob,
        size / 2,
        Some(Fill::Solid(if on { 0xFF_FF_FF } else { MUTED })),
        None,
    );
}

/// The arrow of a drop-down list, centred in `rc`.
pub fn chevron(dc: HDC, rc: RECT, size: i32, color: u32) {
    let (cx, cy) = ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
    shape(dc, rc, Some(Fill::Solid(color)), None, |p| {
        let points = [
            (cx - size, cy - size / 2),
            (cx + size, cy - size / 2),
            (cx, cy + size / 2 + 1),
        ]
        .map(|(x, y)| Point { X: x, Y: y });
        // SAFETY: valid path; the points live for the call.
        unsafe { GdipAddPathPolygonI(p, points.as_ptr(), 3) };
    });
}

/// Dark scroll bar for a drop-down's list, where Windows has that theme.
pub fn dark_scrollbar(list: HWND) {
    // SAFETY: valid window; an unknown theme name is ignored.
    let _ = unsafe {
        windows::Win32::UI::Controls::SetWindowTheme(
            list,
            windows::core::w!("DarkMode_Explorer"),
            PCWSTR::null(),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance contrast.
    fn contrast(a: u32, b: u32) -> f64 {
        let lum = |c: u32| {
            let ch = |s: u32| {
                let v = f64::from(c >> s & 0xFF) / 255.0;
                if v <= 0.040_45 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn text_is_readable() {
        for bg in [INK, RAIL, FIELD] {
            assert!(contrast(TEXT, bg) > 7.0);
            assert!(contrast(MUTED, bg) > 4.5);
        }
        // White on both ends of the record button.
        assert!(contrast(0xFF_FF_FF, MAGENTA) > 4.5);
        assert!(contrast(0xFF_FF_FF, VIOLET) > 4.5);
    }

    #[test]
    fn colour_order() {
        assert_eq!(colorref(0x11_22_33).0, 0x33_22_11);
        assert_eq!(mix(0x00_00_00, 0xFF_FF_FF, 0), 0);
        assert_eq!(mix(0x00_00_00, 0xFF_FF_FF, 100), 0xFF_FF_FF);
    }
}
