//! 智能转速曲线的二级编辑窗口：可拖拽的折线编辑器。
//!
//! 设计：
//! - 主窗口只画曲线缩略图；点击「编辑曲线」打开本窗口。
//! - 窗口内用自绘坐标系（X 温度 20–100°C，Y 转速 800–3500 RPM）。
//! - 操作：拖动圆点、双击空白添加、右键圆点删除、底部「重置默认 / 取消 / 应用」。
//! - 键盘：Esc 取消、Enter 应用。
//! - 所有绘制走内存 DC 双缓冲，避免闪烁。

#![allow(dead_code)]

use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
    VK_BACK, VK_DELETE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, GetClientRect, GetSystemMetrics,
    GetWindowRect, LoadCursorW, RegisterClassW, SetCursor, SetWindowPos, ShowWindow, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDC_CROSS, IDC_HAND, SM_CXSCREEN, SM_CYSCREEN,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW, WNDCLASS_STYLES, WS_CAPTION,
    WS_EX_TOOLWINDOW, WS_SYSMENU,
};

use super::painter::{
    colorref, contains, lparam_xy, pcw, rect, srect, spx, text_out, wide, Fonts, Painter,
    with_alpha, C_ACCENT, C_ACCENT_DARK, C_ACCENT_HOVER, C_BG, C_BG_TOP, C_BORDER, C_BTN,
    C_BTN_HOVER, C_CARD, C_CARD_TOP, C_GRID, C_GRID_HI, C_TEXT, C_TEXT2, C_TEXT3,
};
use super::{invalidate_main, App};

pub const CURVE_TITLE: &str = "智能转速曲线 · BS1 散热器";
const PLOT_TEMP_MIN: f32 = 20.0;
const PLOT_TEMP_MAX: f32 = 100.0;
const PLOT_RPM_MIN: f32 = crate::smart::DEFAULT_MIN_RPM as f32;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// 曲线编辑页的 Y 轴上限：随当前供电模式变化（5V=2700，9V/20V=3000）。
static PLOT_RPM_MAX: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(crate::smart::DEFAULT_MAX_RPM);

fn plot_rpm_max() -> f32 {
    PLOT_RPM_MAX.load(std::sync::atomic::Ordering::Relaxed) as f32
}
const HIT_RADIUS: f32 = 12.0;

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

pub struct CurveState {
    pub hwnd: HWND,
    pub points: Vec<(f32, u16)>,
    pub hover: Option<usize>,
    pub button_hover: Option<CurveButton>,
    pub drag: Option<usize>,
    pub pressed: Option<CurveButton>,
    pub status: String,
    pub visible: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CurveButton {
    Reset,
    Official,
    Gentle,
    Cancel,
    Apply,
}

impl CurveState {
    pub fn new() -> CurveState {
        CurveState {
            hwnd: HWND::default(),
            points: Vec::new(),
            hover: None,
            button_hover: None,
            drag: None,
            pressed: None,
            status: String::new(),
            visible: false,
        }
    }
}

// ---------------------------------------------------------------------------
// 几何布局
// ---------------------------------------------------------------------------

struct CurveLayout {
    client_w: i32,
    client_h: i32,
    plot: RECT,
    reset: RECT,
    official: RECT,
    gentle: RECT,
    cancel: RECT,
    apply: RECT,
    info: RECT,
    hint: RECT,
}

impl CurveLayout {
    fn new(scale: f32) -> CurveLayout {
        let client_w = spx(560.0, scale);
        let client_h = spx(496.0, scale);
        let plot = srect(64.0, 84.0, 468.0, 288.0, scale);
        let btn_y = client_h as f32 / scale - 62.0;
        let reset = srect(24.0, btn_y, 100.0, 34.0, scale);
        let official = srect(132.0, btn_y, 80.0, 34.0, scale);
        let gentle = srect(220.0, btn_y, 80.0, 34.0, scale);
        let apply = srect(560.0 - 24.0 - 104.0, btn_y, 104.0, 34.0, scale);
        let cancel = srect(560.0 - 24.0 - 104.0 - 12.0 - 96.0, btn_y, 96.0, 34.0, scale);
        let info = srect(24.0, btn_y - 30.0, 512.0, 22.0, scale);
        let hint = srect(24.0, 56.0, 512.0, 20.0, scale);
        CurveLayout {
            client_w,
            client_h,
            plot,
            reset,
            official,
            gentle,
            cancel,
            apply,
            info,
            hint,
        }
    }
}

// ---------------------------------------------------------------------------
// 打开 / 关闭
// ---------------------------------------------------------------------------

pub(super) unsafe fn open(app: &mut App) {
    // Y 轴上限跟随供电（5V=2700，9V/20V=3000，与官方曲线编辑器一致）。
    let power_max = app.shared.lock().power_max_rpm();
    PLOT_RPM_MAX.store(power_max, std::sync::atomic::Ordering::Relaxed);
    if app.curve.hwnd == HWND::default() {
        if let Err(err) = create_window(app) {
            app.set_error(&format!("无法打开曲线编辑窗口：{err}"));
            return;
        }
    }
    // 每次打开都从配置重新载入，丢弃上次未保存的修改。
    let mut points = app.load_curve_points();
    normalize(&mut points);
    app.curve.points = points;
    app.curve.hover = None;
    app.curve.button_hover = None;
    app.curve.drag = None;
    app.curve.pressed = None;
    app.curve.status = curve_status(&app.curve.points, None);
    app.curve.visible = true;

    let hwnd = app.curve.hwnd;
    let _ = ShowWindow(hwnd, SW_SHOW);
    let layout = CurveLayout::new(app.scale);
    let mut rc = RECT::default();
    let _ = GetWindowRect(app.hwnd, &mut rc);
    let x = (rc.left + (rc.right - rc.left) / 2 - layout.client_w / 2).max(0);
    let y = (rc.top + (rc.bottom - rc.top) / 2 - layout.client_h / 2).max(0);
    let _ = SetWindowPos(
        hwnd,
        None,
        x,
        y,
        0,
        0,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
    // 曲线窗口尺寸在创建时已按当前缩放算好；主窗口 DPI 变化时这里动态调整。
    resize_curve_window(app);
    let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
    invalidate_curve(hwnd);
}

pub(super) unsafe fn close(app: &mut App) {
    if app.curve.hwnd != HWND::default() {
        let _ = ShowWindow(app.curve.hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
    }
    app.curve.visible = false;
    app.curve.drag = None;
    app.curve.hover = None;
    app.curve.button_hover = None;
    app.curve.pressed = None;
}

unsafe fn create_window(app: &mut App) -> Result<(), String> {
    let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
        .map_err(|e| format!("GetModuleHandleW: {e}"))?;
    let class = wide("Bs1CtlCurveWnd");
    let cursor = LoadCursorW(None, IDC_ARROW).map_err(|e| format!("LoadCursorW: {e}"))?;
    let wc = WNDCLASSW {
        style: WNDCLASS_STYLES(CS_DBLCLKS.0 | CS_HREDRAW.0 | CS_VREDRAW.0),
        lpfnWndProc: Some(wndproc),
        hInstance: HINSTANCE(hinstance.0),
        hCursor: cursor,
        lpszClassName: pcw(&class),
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        let err = GetLastError();
        if err.0 != 1410 {
            return Err(format!("RegisterClassW(曲线窗口): {err:?}"));
        }
    }
    let layout = CurveLayout::new(app.scale);
    let mut rc = rect(0, 0, layout.client_w, layout.client_h);
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
    let exstyle = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0);
    AdjustWindowRectEx(&mut rc, style, false, exstyle)
        .map_err(|e| format!("AdjustWindowRectEx: {e}"))?;
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let screen_h = GetSystemMetrics(SM_CYSCREEN);
    let title = wide(CURVE_TITLE);
    let hwnd = CreateWindowExW(
        exstyle,
        pcw(&class),
        pcw(&title),
        style,
        (screen_w - w) / 2,
        (screen_h - h) / 2,
        w,
        h,
        Some(app.hwnd),
        None,
        Some(HINSTANCE(hinstance.0)),
        None,
    )
    .map_err(|e| format!("CreateWindowExW(曲线窗口): {e}"))?;
    let dark: i32 = 1;
    let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
        hwnd,
        windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
        &dark as *const i32 as *const _,
        std::mem::size_of::<i32>() as u32,
    );
    app.curve.hwnd = hwnd;
    Ok(())
}

pub(super) unsafe fn resize_curve_window(app: &mut App) {
    if app.curve.hwnd == HWND::default() {
        return;
    }
    let layout = CurveLayout::new(app.scale);
    let mut rc = rect(0, 0, layout.client_w, layout.client_h);
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
    let exstyle = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0);
    if AdjustWindowRectEx(&mut rc, style, false, exstyle).is_ok() {
        let _ = SetWindowPos(
            app.curve.hwnd,
            None,
            0,
            0,
            rc.right - rc.left,
            rc.bottom - rc.top,
            SWP_NOMOVE_ | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

const SWP_NOMOVE_: windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS =
    windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE;

pub(super) unsafe fn invalidate_curve(hwnd: HWND) {
    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
}

// ---------------------------------------------------------------------------
// 曲线数据处理
// ---------------------------------------------------------------------------

fn normalize(points: &mut Vec<(f32, u16)>) {
    if points.is_empty() {
        points.extend_from_slice(crate::smart::DEFAULT_CURVE);
    }
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    // 温度相同的点合并（保留后写入的转速）。
    let mut deduped: Vec<(f32, u16)> = Vec::with_capacity(points.len());
    for &(t, rpm) in points.iter() {
        let t = t.clamp(PLOT_TEMP_MIN, PLOT_TEMP_MAX);
        let rpm = rpm.clamp(PLOT_RPM_MIN as u16, plot_rpm_max() as u16);
        match deduped.last_mut() {
            Some(last) if (last.0 - t).abs() < 0.5 => last.1 = rpm,
            _ => deduped.push((t, rpm)),
        }
    }
    *points = deduped;
}

fn curve_status(points: &[(f32, u16)], index: Option<usize>) -> String {
    match index.and_then(|i| points.get(i).map(|p| (i, *p))) {
        Some((i, (t, rpm))) => format!("第 {} 点：{:.0}°C → {} RPM", i + 1, t, rpm),
        None => format!(
            "共 {} 个点 · 拖动圆点调整，双击空白处添加，右键删除",
            points.len()
        ),
    }
}

fn x_to_temp(plot: &RECT, x: i32) -> f32 {
    let w = (plot.right - plot.left).max(1) as f32;
    let ratio = ((x - plot.left) as f32 / w).clamp(0.0, 1.0);
    PLOT_TEMP_MIN + ratio * (PLOT_TEMP_MAX - PLOT_TEMP_MIN)
}

fn y_to_rpm(plot: &RECT, y: i32) -> f32 {
    let h = (plot.bottom - plot.top).max(1) as f32;
    let ratio = ((plot.bottom - y) as f32 / h).clamp(0.0, 1.0);
    PLOT_RPM_MIN + ratio * (plot_rpm_max() - PLOT_RPM_MIN)
}

fn point_xy(plot: &RECT, t: f32, rpm: u16) -> (i32, i32) {
    let w = (plot.right - plot.left).max(1) as f32;
    let h = (plot.bottom - plot.top).max(1) as f32;
    let x = plot.left as f32
        + ((t.clamp(PLOT_TEMP_MIN, PLOT_TEMP_MAX) - PLOT_TEMP_MIN) / (PLOT_TEMP_MAX - PLOT_TEMP_MIN))
            * w;
    let y = plot.bottom as f32
        - ((rpm as f32 - PLOT_RPM_MIN) / (plot_rpm_max() - PLOT_RPM_MIN)).clamp(0.0, 1.0) * h;
    (x.round() as i32, y.round() as i32)
}

fn hit_point(points: &[(f32, u16)], plot: &RECT, x: i32, y: i32, scale: f32) -> Option<usize> {
    let mut best: Option<(usize, i32)> = None;
    for (i, &(t, rpm)) in points.iter().enumerate() {
        let (px, py) = point_xy(plot, t, rpm);
        let dx = px - x;
        let dy = py - y;
        let dist = dx * dx + dy * dy;
        let radius = (HIT_RADIUS * scale) as i32;
        if dist <= radius * radius {
            match best {
                Some((_, best_dist)) if best_dist <= dist => {}
                _ => best = Some((i, dist)),
            }
        }
    }
    best.map(|(i, _)| i)
}

// ---------------------------------------------------------------------------
// 绘制
// ---------------------------------------------------------------------------

unsafe fn paint(app: &mut App, hdc: HDC) {
    let scale = app.scale;
    let layout = CurveLayout::new(scale);
    let fonts = &app.fonts;
    let curve = &app.curve;

    // 背景
    let bg = CreateSolidBrush(colorref(C_BG));
    let full = rect(0, 0, layout.client_w, layout.client_h);
    FillRect(hdc, &full, bg);
    let _ = DeleteObject(HGDIOBJ(bg.0));
    if let Some(painter) = Painter::new(hdc) {
        painter.fill_round_gradient(full, 0.0, C_BG_TOP, C_BG);
    }

    // 标题与提示
    text_out(
        hdc,
        "智能转速曲线",
        srect(24.0, 18.0, 300.0, 30.0, scale),
        fonts.normal,
        C_TEXT,
        0,
    );
    text_out(
        hdc,
        "拖动圆点调整 · 双击空白处添加 · 右键删除；下方可一键载入官方曲线",
        srect(24.0, 44.0, 512.0, 20.0, scale),
        fonts.tiny,
        C_TEXT3,
        0,
    );

    if let Some(painter) = Painter::new(hdc) {
        let plot = layout.plot;
        // 坐标区背景卡片（比窗口底色略亮，带细描边）
        painter.fill_round_gradient(plot, 10.0 * scale, C_CARD_TOP, C_CARD);
        painter.stroke_round(plot, 10.0 * scale, 1.0 * scale, C_BORDER);

        // 网格与刻度
        let mut t = PLOT_TEMP_MIN;
        while t <= PLOT_TEMP_MAX + 0.01 {
            let x = point_xy(&plot, t, PLOT_RPM_MIN as u16).0;
            let major = ((t as i32) % 20) == 0;
            painter.dashed_v(
                plot.top,
                plot.bottom,
                x,
                if major { C_GRID_HI_VALUE } else { C_GRID },
                4,
                4,
            );
            if major {
                text_out(
                    hdc,
                    &format!("{t:.0}°C"),
                    rect(x - 24, plot.bottom + 6, 48, 18),
                    fonts.tiny,
                    C_TEXT3,
                    1,
                );
            }
            t += 10.0;
        }
        // 800 RPM 基线
        {
            let y = point_xy(&plot, PLOT_TEMP_MIN, PLOT_RPM_MIN as u16).1;
            painter.dashed_h(plot.left, plot.right, y, C_GRID, 4, 4);
        }
        let mut rpm = PLOT_RPM_MIN + 200.0;
        while rpm <= plot_rpm_max() + 0.01 {
            let y = point_xy(&plot, PLOT_TEMP_MIN, rpm as u16).1;
            painter.dashed_h(plot.left, plot.right, y, C_GRID_HI_VALUE, 4, 4);
            text_out(
                hdc,
                &format!("{}", rpm as i32),
                rect(plot.left - 56, y - 10, 50, 20),
                fonts.tiny,
                C_TEXT3,
                2,
            );
            rpm += 300.0;
        }
        // 轴标注
        text_out(
            hdc,
            "RPM",
            rect(plot.left - 56, plot.top - 22, 50, 18),
            fonts.tiny,
            C_TEXT3,
            2,
        );

        // 折线
        let pts: Vec<(i32, i32)> = curve
            .points
            .iter()
            .map(|&(t, rpm)| point_xy(&plot, t, rpm))
            .collect();
        painter.polyline(&pts, 2.0 * scale, C_ACCENT);

        // 数据点
        for (i, &(t, rpm)) in curve.points.iter().enumerate() {
            let (x, y) = point_xy(&plot, t, rpm);
            let active = curve.drag == Some(i) || curve.hover == Some(i);
            let r = if active { 7.0 } else { 5.0 } * scale;
            painter.fill_circle(x, y, r + 2.0 * scale, C_CARD);
            painter.fill_circle(x, y, r, if active { C_ACCENT_HOVER } else { C_CARD });
            if !active {
                // 描边小圆：再画一圈稍大的底色 + 半径 r 的强调色描边近似
                painter.fill_circle(x, y, r, C_CARD);
                let ring = 2.0 * scale;
                painter.fill_circle(x, y, r, C_ACCENT);
                painter.fill_circle(x, y, r - ring, C_CARD);
            }
        }

        // 曲线区域内的提示文字（无点时）
        if curve.points.is_empty() {
            text_out(
                hdc,
                "曲线为空，点击「重置默认」恢复",
                plot,
                fonts.small,
                C_TEXT3,
                1,
            );
        }

        // 按钮
        draw_button(
            &painter,
            hdc,
            &layout.reset,
            "重置默认",
            curve.pressed == Some(CurveButton::Reset),
            curve.button_hover == Some(CurveButton::Reset),
            false,
            scale,
            fonts,
            C_BTN,
            C_BTN_HOVER,
        );
        draw_button(
            &painter,
            hdc,
            &layout.official,
            "官方",
            curve.pressed == Some(CurveButton::Official),
            curve.button_hover == Some(CurveButton::Official),
            false,
            scale,
            fonts,
            C_BTN,
            C_BTN_HOVER,
        );
        draw_button(
            &painter,
            hdc,
            &layout.gentle,
            "温和",
            curve.pressed == Some(CurveButton::Gentle),
            curve.button_hover == Some(CurveButton::Gentle),
            false,
            scale,
            fonts,
            C_BTN,
            C_BTN_HOVER,
        );
        draw_button(
            &painter,
            hdc,
            &layout.cancel,
            "取消",
            curve.pressed == Some(CurveButton::Cancel),
            curve.button_hover == Some(CurveButton::Cancel),
            false,
            scale,
            fonts,
            C_BTN,
            C_BTN_HOVER,
        );
        draw_button(
            &painter,
            hdc,
            &layout.apply,
            "应用",
            curve.pressed == Some(CurveButton::Apply),
            curve.button_hover == Some(CurveButton::Apply),
            true,
            scale,
            fonts,
            C_ACCENT,
            C_ACCENT_HOVER,
        );
    }

    text_out(hdc, &curve.status, layout.info, fonts.small, C_TEXT2, 0);
    let _ = layout.hint;
}

fn draw_button(
    painter: &Painter,
    hdc: HDC,
    r: &RECT,
    label: &str,
    pressed: bool,
    hovered: bool,
    accent: bool,
    scale: f32,
    fonts: &Fonts,
    base: u32,
    hover: u32,
) {
    painter.fill_round(
        *r,
        9.0 * scale,
        if accent {
            if pressed {
                with_alpha(C_ACCENT, 0xCC)
            } else if hovered {
                C_ACCENT_HOVER
            } else {
                C_ACCENT
            }
        } else if pressed {
            C_BTN_HOVER
        } else if hovered {
            hover
        } else {
            base
        },
    );
    let color = if accent {
        C_ACCENT_DARK
    } else if hovered {
        C_TEXT
    } else {
        C_TEXT2
    };
    unsafe {
        text_out(hdc, label, *r, fonts.normal, color, 1);
    }
}

const C_GRID_HI_VALUE: u32 = C_GRID_HI;

// ---------------------------------------------------------------------------
// 消息循环
// ---------------------------------------------------------------------------

fn client_rect_of(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    rc
}

fn button_at(layout: &CurveLayout, x: i32, y: i32) -> Option<CurveButton> {
    [
        (CurveButton::Reset, &layout.reset),
        (CurveButton::Official, &layout.official),
        (CurveButton::Gentle, &layout.gentle),
        (CurveButton::Cancel, &layout.cancel),
        (CurveButton::Apply, &layout.apply),
    ]
    .into_iter()
    .find_map(|(button, rect)| contains(rect, x, y).then_some(button))
}

pub(super) unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let app_ptr = super::app_ptr();
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *app_ptr;
    if app.curve.hwnd == HWND::default() {
        app.curve.hwnd = hwnd;
    }
    let scale = app.scale;
    let layout = CurveLayout::new(scale);

    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            on_paint(app, hwnd, hdc, &layout);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam.0);
            if contains(&layout.apply, x, y) {
                app.curve.pressed = Some(CurveButton::Apply);
                invalidate_curve(hwnd);
            } else if contains(&layout.cancel, x, y) {
                app.curve.pressed = Some(CurveButton::Cancel);
                invalidate_curve(hwnd);
            } else if contains(&layout.reset, x, y) {
                app.curve.pressed = Some(CurveButton::Reset);
                invalidate_curve(hwnd);
            } else if contains(&layout.official, x, y) {
                app.curve.pressed = Some(CurveButton::Official);
                invalidate_curve(hwnd);
            } else if contains(&layout.gentle, x, y) {
                app.curve.pressed = Some(CurveButton::Gentle);
                invalidate_curve(hwnd);
            } else if contains(&layout.plot, x, y) {
                if let Some(index) = hit_point(&app.curve.points, &layout.plot, x, y, scale) {
                    app.curve.drag = Some(index);
                    SetCapture(hwnd);
                    app.curve.hover = Some(index);
                    app.curve.status = curve_status(&app.curve.points, Some(index));
                    invalidate_curve(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = lparam_xy(lparam.0);
            if contains(&layout.plot, x, y) {
                if hit_point(&app.curve.points, &layout.plot, x, y, scale).is_none() {
                    let temp = x_to_temp(&layout.plot, x).round();
                    let rpm = y_to_rpm(&layout.plot, y).round() as u16;
                    app.curve.points.push((temp, rpm));
                    normalize(&mut app.curve.points);
                    app.curve.status = curve_status(&app.curve.points, None);
                    invalidate_curve(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_xy(lparam.0);
            let mut changed = false;
            if let Some(index) = app.curve.drag {
                if let Some(point) = app.curve.points.get_mut(index) {
                    point.0 = x_to_temp(&layout.plot, x).round();
                    point.1 = y_to_rpm(&layout.plot, y).round() as u16;
                    changed = true;
                }
            } else {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);

                let hover = hit_point(&app.curve.points, &layout.plot, x, y, scale);
                if hover != app.curve.hover {
                    app.curve.hover = hover;
                    app.curve.status = curve_status(&app.curve.points, hover);
                    changed = true;
                }
                let button_hover = button_at(&layout, x, y);
                if button_hover != app.curve.button_hover {
                    app.curve.button_hover = button_hover;
                    changed = true;
                }
                let cursor = if hover.is_some() || button_hover.is_some() {
                    IDC_HAND
                } else if contains(&layout.plot, x, y) {
                    IDC_CROSS
                } else {
                    IDC_ARROW
                };
                if let Ok(c) = LoadCursorW(None, cursor) {
                    SetCursor(Some(c));
                }
            }
            if changed {
                invalidate_curve(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut changed = false;
            if app.curve.hover.take().is_some() {
                app.curve.status = curve_status(&app.curve.points, None);
                changed = true;
            }
            if app.curve.button_hover.take().is_some() {
                changed = true;
            }
            if changed {
                invalidate_curve(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_xy(lparam.0);
            if let Some(dragging) = app.curve.drag.take() {
                let _ = ReleaseCapture();
                let moved = app.curve.points.get(dragging).copied();
                if let Some((t, rpm)) = moved {
                    normalize(&mut app.curve.points);
                    if let Some(index) = app
                        .curve
                        .points
                        .iter()
                        .position(|&(pt, pr)| (pt - t).abs() < 0.5 && pr == rpm)
                    {
                        app.curve.status = curve_status(&app.curve.points, Some(index));
                    } else {
                        app.curve.status = curve_status(&app.curve.points, None);
                    }
                }
                invalidate_curve(hwnd);
                LRESULT(0)
            } else {
                let pressed = app.curve.pressed.take();
                if let Some(button) = pressed {
                    let inside = match button {
                        CurveButton::Apply => contains(&layout.apply, x, y),
                        CurveButton::Cancel => contains(&layout.cancel, x, y),
                        CurveButton::Reset => contains(&layout.reset, x, y),
                        CurveButton::Official => contains(&layout.official, x, y),
                        CurveButton::Gentle => contains(&layout.gentle, x, y),
                    };
                    invalidate_curve(hwnd);
                    if inside {
                        match button {
                            CurveButton::Apply => {
                                let mut points = app.curve.points.clone();
                                normalize(&mut points);
                                app.apply_curve(&points);
                                close(app);
                                invalidate_main();
                            }
                            CurveButton::Cancel => {
                                close(app);
                            }
                            CurveButton::Reset => {
                                let power_max = app.shared.lock().power_max_rpm();
        app.curve.points = crate::smart::default_curve(power_max);
                                app.curve.status = curve_status(&app.curve.points, None);
                                invalidate_curve(hwnd);
                            }
                            CurveButton::Official => {
                                app.curve.points = crate::smart::OFFICIAL_CONFIG_CURVE.to_vec();
                                app.curve.status =
                                    "已载入官方配置文件曲线（60°C→2100），点「应用」生效"
                                        .to_string();
                                invalidate_curve(hwnd);
                            }
                            CurveButton::Gentle => {
                                app.curve.points = crate::smart::OFFICIAL_FALLBACK_CURVE.to_vec();
                                app.curve.status =
                                    "已载入官方内置温和曲线（60°C→1600），点「应用」生效"
                                        .to_string();
                                invalidate_curve(hwnd);
                            }
                        }
                    }
                }
                LRESULT(0)
            }
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_xy(lparam.0);
            if contains(&layout.plot, x, y) {
                if let Some(index) = hit_point(&app.curve.points, &layout.plot, x, y, scale) {
                    if app.curve.points.len() > 2 {
                        app.curve.points.remove(index);
                        app.curve.hover = None;
                        app.curve.drag = None;
                        app.curve.status = curve_status(&app.curve.points, None);
                        invalidate_curve(hwnd);
                    } else {
                        app.curve.status = "至少保留 2 个点（先添加新点再删除）".to_string();
                        invalidate_curve(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u32;
            if key == VK_ESCAPE.0 as u32 {
                close(app);
                LRESULT(0)
            } else if key == VK_RETURN.0 as u32 {
                app.apply_curve(&app.curve.points.clone());
                close(app);
                invalidate_main();
                LRESULT(0)
            } else if key == VK_DELETE.0 as u32 || key == VK_BACK.0 as u32 {
                if let Some(index) = app.curve.hover {
                    if app.curve.points.len() > 2 {
                        app.curve.points.remove(index);
                        app.curve.hover = None;
                        app.curve.status = curve_status(&app.curve.points, None);
                        invalidate_curve(hwnd);
                    }
                }
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_CLOSE => {
            close(app);
            LRESULT(0)
        }
        WM_DESTROY => {
            app.curve.hwnd = HWND::default();
            app.curve.visible = false;
            LRESULT(0)
        }
        WM_SETCURSOR => DefWindowProcW(hwnd, msg, wparam, lparam),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn on_paint(app: &mut App, hwnd: HWND, hdc: HDC, layout: &CurveLayout) {
    // 双缓冲
    let client = client_rect_of(hwnd);
    let mem_dc = CreateCompatibleDC(Some(hdc));
    let bitmap = CreateCompatibleBitmap(hdc, client.right.max(1), client.bottom.max(1));
    if !mem_dc.is_invalid() && !bitmap.is_invalid() {
        let old = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, HGDIOBJ(bitmap.0));
        paint(app, mem_dc);
        let _ = BitBlt(
            hdc,
            0,
            0,
            layout.client_w,
            layout.client_h,
            Some(mem_dc),
            0,
            0,
            SRCCOPY,
        );
        windows::Win32::Graphics::Gdi::SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem_dc);
    } else {
        paint(app, hdc);
    }
}
