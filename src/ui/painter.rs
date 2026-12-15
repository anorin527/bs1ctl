//! 自绘 UI 的公共绘图基础设施：调色板、字体、GDI+ 绘制器、文字输出。
//!
//! 所有界面（主窗口、曲线编辑窗口）共用这里的调色板与字体，保证风格一致。

#![allow(dead_code)]

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DrawTextW, SelectObject, SetBkMode, SetTextColor, BACKGROUND_MODE,
    DRAW_TEXT_FORMAT, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY,
    HFONT, HGDIOBJ, HDC,
};
use windows::Win32::Graphics::GdiPlus::{
    GdipAddPathArc, GdipAddPathLine, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath,
    GdipCreateLineBrushFromRectI, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush,
    GdipDeleteGraphics, GdipDeletePath, GdipDeletePen, GdipDrawLineI, GdipDrawLinesI, GdipDrawPath,
    GdipFillEllipseI, GdipFillPath, GdipFlush, GdipSetPenEndCap, GdipSetPenLineJoin,
    GdipSetPenStartCap, GdipSetSmoothingMode, FillModeAlternate, FlushIntentionSync, GpBrush,
    GpGraphics, GpLineGradient, GpPath, GpPen, GpSolidFill, LineCapRound, LineJoinRound,
    LinearGradientModeVertical, Point, SmoothingModeAntiAlias, UnitPixel, WrapModeTile,
};

// ---------------------------------------------------------------------------
// 调色板（GDI+ ARGB，0xAARRGGBB）
// ---------------------------------------------------------------------------

pub const C_BG: u32 = 0xFF0B1118;
pub const C_BG_TOP: u32 = 0xFF111B26;
pub const C_CARD: u32 = 0xFF121B25;
pub const C_CARD_TOP: u32 = 0xFF182837;
pub const C_CARD_HI: u32 = 0xFF1E2D3C;
pub const C_BORDER: u32 = 0xFF26384A;
pub const C_GRID: u32 = 0xFF223142;
pub const C_GRID_HI: u32 = 0xFF2E4154;
pub const C_TEXT: u32 = 0xFFF4F8FC;
pub const C_TEXT2: u32 = 0xFFA9B8CA;
pub const C_TEXT3: u32 = 0xFF7D8FA4;
pub const C_ACCENT: u32 = 0xFF56C8FF;
pub const C_ACCENT_HOVER: u32 = 0xFF8BDBFF;
pub const C_ACCENT_DARK: u32 = 0xFF042130;
pub const C_ACCENT_SOFT: u32 = 0x2B56C8FF;
pub const C_BTN: u32 = 0xFF1B2A39;
pub const C_BTN_HOVER: u32 = 0xFF293D51;
pub const C_BTN_PRESS: u32 = 0xFF12202D;
pub const C_BTN_DISABLED: u32 = 0xFF141F2A;
pub const C_TRACK: u32 = 0xFF293B4D;
pub const C_TRACK_HOVER: u32 = 0xFF354A60;
pub const C_TRACK_DISABLED: u32 = 0xFF182531;
pub const C_CHIP: u32 = 0xFF1A2B3C;
pub const C_RED: u32 = 0xFFFF7A7A;
pub const C_RED_SOFT: u32 = 0x2BFF7A7A;
pub const C_GREEN: u32 = 0xFF59DFA0;
pub const C_AMBER: u32 = 0xFFF2B55C;
pub const C_AMBER_SOFT: u32 = 0x2BF2B55C;

// 文本对齐（与 DT_* 数值一致，便于和 DRAW_TEXT_FORMAT 组合）
pub const DT_LEFT: u32 = 0x0000;
pub const DT_CENTER: u32 = 0x0001;
pub const DT_RIGHT: u32 = 0x0002;
pub const DT_VCENTER: u32 = 0x0004;
pub const DT_SINGLELINE: u32 = 0x0020;
pub const DT_END_ELLIPSIS: u32 = 0x8000;
pub const DT_NOPREFIX: u32 = 0x0800;

// ---------------------------------------------------------------------------
// 基础小工具
// ---------------------------------------------------------------------------

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn pcw(v: &[u16]) -> PCWSTR {
    PCWSTR::from_raw(v.as_ptr())
}

pub fn colorref(argb: u32) -> COLORREF {
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    COLORREF(r | (g << 8) | (b << 16))
}

pub fn with_alpha(argb: u32, alpha: u8) -> u32 {
    (argb & 0x00FF_FFFF) | ((alpha as u32) << 24)
}

pub fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

pub fn contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub fn center_y(r: &RECT) -> i32 {
    (r.top + r.bottom) / 2
}

pub fn lparam_xy(lparam: isize) -> (i32, i32) {
    let v = lparam as u32;
    ((v & 0xFFFF) as i32, ((v >> 16) & 0xFFFF) as i32)
}

/// 96dpi 逻辑像素 → 物理像素。
pub fn spx(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

pub fn srect(x: f32, y: f32, w: f32, h: f32, scale: f32) -> RECT {
    rect(spx(x, scale), spx(y, scale), spx(w, scale), spx(h, scale))
}

// ---------------------------------------------------------------------------
// 字体
// ---------------------------------------------------------------------------

pub struct Fonts {
    pub tiny: HFONT,
    pub small: HFONT,
    pub normal: HFONT,
    pub huge: HFONT,
}

impl Fonts {
    pub unsafe fn new(scale: f32) -> Fonts {
        Fonts {
            tiny: make_font(12.0 * scale, 400),
            small: make_font(14.0 * scale, 400),
            normal: make_font(17.0 * scale, 500),
            huge: make_font(40.0 * scale, 700),
        }
    }

    pub unsafe fn delete(&self) {
        for f in [self.tiny, self.small, self.normal, self.huge] {
            delete_font(f);
        }
    }
}

pub unsafe fn delete_font(font: HFONT) {
    let _ = windows::Win32::Graphics::Gdi::DeleteObject(HGDIOBJ(font.0));
}

unsafe fn make_font(px: f32, weight: i32) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    CreateFontW(
        -(px.round() as i32),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        FONT_CHARSET(1),          // DEFAULT_CHARSET
        FONT_OUTPUT_PRECISION(0), // OUT_DEFAULT_PRECIS
        FONT_CLIP_PRECISION(0),   // CLIP_DEFAULT_PRECIS
        FONT_QUALITY(5),          // CLEARTYPE_QUALITY
        0,
        pcw(&face),
    )
}

/// 用给定字体量出一段文字的像素宽度。
pub unsafe fn text_width(hdc: HDC, text: &str, font: HFONT) -> i32 {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::GetTextExtentPoint32W;
    let mut buf: Vec<u16> = text.encode_utf16().collect();
    if buf.is_empty() {
        return 0;
    }
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    let mut size = SIZE::default();
    let _ = GetTextExtentPoint32W(hdc, &buf, &mut size);
    SelectObject(hdc, old);
    let _ = &mut buf;
    size.cx
}

// ---------------------------------------------------------------------------
// 文字输出
// ---------------------------------------------------------------------------

pub unsafe fn text_out(hdc: HDC, text: &str, r: RECT, font: HFONT, argb: u32, align: u32) {
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, BACKGROUND_MODE(1)); // TRANSPARENT
    SetTextColor(hdc, colorref(argb));
    let mut buf: Vec<u16> = text.encode_utf16().collect();
    if buf.is_empty() {
        buf.push(b' ' as u16);
    }
    let mut rc = r;
    DrawTextW(
        hdc,
        &mut buf,
        &mut rc,
        DRAW_TEXT_FORMAT(align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS),
    );
    SelectObject(hdc, old);
}

/// 多行文字（用于说明段落），不做省略。
pub unsafe fn text_wrap(hdc: HDC, text: &str, r: RECT, font: HFONT, argb: u32, align: u32) {
    use windows::Win32::Graphics::Gdi::{DT_WORDBREAK, DT_EDITCONTROL};
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, BACKGROUND_MODE(1));
    SetTextColor(hdc, colorref(argb));
    let mut buf: Vec<u16> = text.encode_utf16().collect();
    let mut rc = r;
    DrawTextW(
        hdc,
        &mut buf,
        &mut rc,
        DRAW_TEXT_FORMAT(align | DT_WORDBREAK.0 | DT_EDITCONTROL.0 | DT_NOPREFIX),
    );
    SelectObject(hdc, old);
}

// ---------------------------------------------------------------------------
// GDI+ 绘制器（RAII：Flush + 释放 Graphics）
// ---------------------------------------------------------------------------

pub struct Painter {
    g: *mut GpGraphics,
}

impl Painter {
    pub fn new(hdc: HDC) -> Option<Painter> {
        let mut g: *mut GpGraphics = std::ptr::null_mut();
        unsafe {
            if GdipCreateFromHDC(hdc, &mut g).0 == 0 && !g.is_null() {
                let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
                Some(Painter { g })
            } else {
                None
            }
        }
    }

    pub fn fill_round(&self, r: RECT, radius: f32, argb: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 != 0 {
                return;
            }
            let path = round_path(r, radius);
            if !path.is_null() {
                let _ = GdipFillPath(self.g, brush as *mut GpBrush, path);
                let _ = GdipDeletePath(path);
            }
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
    }

    pub fn fill_rect(&self, r: RECT, argb: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 != 0 {
                return;
            }
            let _ = windows::Win32::Graphics::GdiPlus::GdipFillRectangleI(
                self.g,
                brush as *mut GpBrush,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
            );
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
    }

    /// 竖向渐变（用于背景与主信息卡）；`top` / `bottom` 为 GDI+ ARGB。
    pub fn fill_round_gradient(&self, r: RECT, radius: f32, top: u32, bottom: u32) {
        unsafe {
            let mut brush: *mut GpLineGradient = std::ptr::null_mut();
            let gp_rect = windows::Win32::Graphics::GdiPlus::Rect {
                X: r.left,
                Y: r.top,
                Width: r.right - r.left,
                Height: r.bottom - r.top,
            };
            if GdipCreateLineBrushFromRectI(
                &gp_rect,
                top,
                bottom,
                LinearGradientModeVertical,
                WrapModeTile,
                &mut brush,
            )
            .0
                != 0
            {
                return;
            }
            let path = round_path(r, radius);
            if !path.is_null() {
                let _ = GdipFillPath(self.g, brush as *mut GpBrush, path);
                let _ = GdipDeletePath(path);
            }
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
    }

    pub fn stroke_round(&self, r: RECT, radius: f32, width: f32, argb: u32) {
        unsafe {
            let mut pen: *mut GpPen = std::ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 != 0 {
                return;
            }
            let path = round_path(r, radius);
            if !path.is_null() {
                let _ = GdipDrawPath(self.g, pen, path);
                let _ = GdipDeletePath(path);
            }
            let _ = GdipDeletePen(pen);
        }
    }

    pub fn fill_circle(&self, cx: i32, cy: i32, radius: f32, argb: u32) {
        unsafe {
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 != 0 {
                return;
            }
            let d = (radius * 2.0).round() as i32;
            let _ = GdipFillEllipseI(self.g, brush as *mut GpBrush, cx - d / 2, cy - d / 2, d, d);
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
    }

    pub fn line(&self, x1: i32, y1: i32, x2: i32, y2: i32, width: f32, argb: u32) {
        unsafe {
            let mut pen: *mut GpPen = std::ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 != 0 {
                return;
            }
            let _ = GdipDrawLineI(self.g, pen, x1, y1, x2, y2);
            let _ = GdipDeletePen(pen);
        }
    }

    pub fn polyline(&self, pts: &[(i32, i32)], width: f32, argb: u32) {
        if pts.len() < 2 {
            return;
        }
        unsafe {
            let mut pen: *mut GpPen = std::ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 != 0 {
                return;
            }
            // 圆角连接 + 圆头端点：避免弧线由多段直线拼成时出现锯齿/尖刺。
            let _ = GdipSetPenLineJoin(pen, LineJoinRound);
            let _ = GdipSetPenStartCap(pen, LineCapRound);
            let _ = GdipSetPenEndCap(pen, LineCapRound);
            let points: Vec<Point> = pts
                .iter()
                .map(|&(x, y)| Point { X: x, Y: y })
                .collect();
            let _ = GdipDrawLinesI(self.g, pen, points.as_ptr(), points.len() as i32);
            let _ = GdipDeletePen(pen);
        }
    }

    /// 虚线（水平或垂直），用短线段模拟，避免 GDI+ dash 状态管理。
    pub fn dashed_h(&self, x1: i32, x2: i32, y: i32, argb: u32, dash: i32, gap: i32) {
        let mut x = x1;
        while x < x2 {
            let end = (x + dash).min(x2);
            self.line(x, y, end, y, 1.0, argb);
            x = end + gap;
        }
    }

    pub fn dashed_v(&self, y1: i32, y2: i32, x: i32, argb: u32, dash: i32, gap: i32) {
        let mut y = y1;
        while y < y2 {
            let end = (y + dash).min(y2);
            self.line(x, y, x, end, 1.0, argb);
            y = end + gap;
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            let _ = GdipFlush(self.g, FlushIntentionSync);
            let _ = GdipDeleteGraphics(self.g);
        }
    }
}

unsafe fn round_path(r: RECT, radius: f32) -> *mut GpPath {
    let mut path: *mut GpPath = std::ptr::null_mut();
    if GdipCreatePath(FillModeAlternate, &mut path).0 != 0 {
        return std::ptr::null_mut();
    }
    let x = r.left as f32;
    let y = r.top as f32;
    let w = (r.right - r.left) as f32;
    let h = (r.bottom - r.top) as f32;
    let d = (radius * 2.0).min(w).min(h).max(0.0);
    if d <= 0.5 {
        let _ = GdipAddPathLine(path, x, y, x + w, y);
        let _ = GdipAddPathLine(path, x + w, y, x + w, y + h);
        let _ = GdipAddPathLine(path, x + w, y + h, x, y + h);
        let _ = GdipAddPathLine(path, x, y + h, x, y);
        let _ = GdipClosePathFigure(path);
        return path;
    }
    let _ = GdipAddPathLine(path, x + radius, y, x + w - radius, y);
    let _ = GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    let _ = GdipAddPathLine(path, x + w, y + radius, x + w, y + h - radius);
    let _ = GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    let _ = GdipAddPathLine(path, x + w - radius, y + h, x + radius, y + h);
    let _ = GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    let _ = GdipAddPathLine(path, x, y + h - radius, x, y + radius);
    let _ = GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    let _ = GdipClosePathFigure(path);
    path
}

/// 便于构造 `*const c_void` 参数的辅助函数。
pub fn as_cvoid<T>(p: *const T) -> *const c_void {
    p as *const c_void
}
