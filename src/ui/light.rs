//! 灯光设置二级窗口：模式（恒亮/呼吸/闪烁/渐变/关闭）、预设颜色、亮度滑杆。
//!
//! 非智能模式下生效；智能转速开启时灯光由固件温控灯效接管，控件整体置灰。
//! 协议见 `analysis\out\rgb-protocol-design.md`：306 字节 RGBConfig + 0x41/0x47×31/0x43。

use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, GetClientRect, GetWindowRect,
    KillTimer, LoadCursorW, RegisterClassW, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SW_HIDE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_TIMER,
    WNDCLASSW, WS_CAPTION, WS_EX_TOOLWINDOW, WS_SYSMENU,
};

use super::painter::{
    colorref, contains, lparam_xy, pcw, rect, srect, spx, text_out, wide, Fonts, Painter, C_ACCENT,
    C_ACCENT_DARK, C_ACCENT_HOVER, C_AMBER, C_AMBER_SOFT, C_BG, C_BTN, C_BTN_DISABLED, C_BTN_HOVER,
    C_CARD, C_CARD_TOP, C_GRID, C_RED, C_TEXT, C_TEXT2, C_TEXT3,
};
use super::{invalidate_main, App};

use crate::protocol::Gear;
use crate::rgb::{LightSettings, Rgb, RgbMode, PALETTE};
use crate::state::Request;

pub const LIGHT_TITLE: &str = "灯光设置 · BS1 散热器";
const MODE_COUNT: usize = 5;
const SWATCH_COUNT: usize = 18;
const TIMER_ID: usize = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

pub struct LightState {
    pub hwnd: HWND,
    pub visible: bool,
    pub mode: RgbMode,
    pub color: Rgb,
    pub brightness: u8,
    pub dragging: bool,
    pub hover: Option<HitTarget>,
    pub pressed: Option<HitTarget>,
    pub status: String,
    pub smart_on: bool,
    /// 当前是否处于超频挡（超频专用灯效，不可调）。
    pub turbo: bool,
    /// 被接管时的提示文案。
    pub blocked_hint: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HitTarget {
    Mode(usize),
    Swatch(usize),
    Slider,
    ResetColor,
    Cancel,
    Apply,
}

impl LightState {
    pub fn new() -> LightState {
        LightState {
            hwnd: HWND::default(),
            visible: false,
            mode: RgbMode::Pure,
            color: LightSettings::default().color,
            brightness: 100,
            dragging: false,
            hover: None,
            pressed: None,
            status: String::new(),
            smart_on: false,
            turbo: false,
            blocked_hint: String::new(),
        }
    }

    pub fn settings(&self) -> LightSettings {
        LightSettings {
            mode: self.mode,
            color: self.color,
            brightness: self.brightness.max(1),
        }
    }
}

// ---------------------------------------------------------------------------
// 布局
// ---------------------------------------------------------------------------

struct LightLayout {
    client_w: i32,
    client_h: i32,
    title: RECT,
    subtitle: RECT,
    warning: RECT,
    mode_label: RECT,
    modes: [RECT; MODE_COUNT],
    color_label: RECT,
    swatches: [RECT; SWATCH_COUNT],
    brightness_label: RECT,
    brightness_value: RECT,
    slider: RECT,
    hint: RECT,
    status: RECT,
    reset_color: RECT,
    cancel: RECT,
    apply: RECT,
}

impl LightLayout {
    fn new(scale: f32) -> LightLayout {
        let client_w = spx(560.0, scale);
        let client_h = spx(430.0, scale);
        let mut modes = [RECT::default(); MODE_COUNT];
        for (i, slot) in modes.iter_mut().enumerate() {
            *slot = srect(24.0 + i as f32 * 100.0, 114.0, 92.0, 34.0, scale);
        }
        let mut swatches = [RECT::default(); SWATCH_COUNT];
        for i in 0..SWATCH_COUNT {
            let row = i / 9;
            let col = i % 9;
            let cx = 24.0 + col as f32 * 56.0 + 14.0;
            let cy = 198.0 + row as f32 * 44.0;
            swatches[i] = srect(cx, cy, 28.0, 28.0, scale);
        }
        LightLayout {
            client_w,
            client_h,
            title: srect(24.0, 18.0, 300.0, 30.0, scale),
            subtitle: srect(24.0, 44.0, 512.0, 20.0, scale),
            warning: srect(24.0, 68.0, 512.0, 20.0, scale),
            mode_label: srect(24.0, 92.0, 200.0, 20.0, scale),
            modes,
            color_label: srect(24.0, 168.0, 200.0, 20.0, scale),
            swatches,
            brightness_label: srect(24.0, 282.0, 200.0, 20.0, scale),
            brightness_value: srect(456.0, 282.0, 80.0, 20.0, scale),
            slider: srect(24.0, 310.0, 432.0, 12.0, scale),
            hint: srect(24.0, 336.0, 512.0, 40.0, scale),
            reset_color: srect(392.0, 166.0, 144.0, 24.0, scale),
            status: srect(24.0, 386.0, 300.0, 22.0, scale),
            cancel: srect(340.0, 382.0, 96.0, 34.0, scale),
            apply: srect(448.0, 382.0, 88.0, 34.0, scale),
        }
    }
}

// ---------------------------------------------------------------------------
// 打开 / 关闭
// ---------------------------------------------------------------------------

pub(super) unsafe fn open(app: &mut App) {
    if app.light.hwnd == HWND::default() {
        if let Err(err) = create_window(app) {
            app.set_error(&format!("无法打开灯光窗口：{err}"));
            return;
        }
    }
    // 从配置同步一次（含智能状态）。
    let (settings, smart_on, rgb_on, turbo) = {
        let cfg = app.cfg.lock().map(|c| c.light).unwrap_or_default();
        let st = app.shared.lock();
        (cfg, st.smart_enabled, st.rgb_on, matches!(st.gear, Some(Gear::Extreme)))
    };
    app.light.mode = settings.mode;
    app.light.color = settings.color;
    app.light.brightness = settings.brightness.max(1);
    app.light.smart_on = smart_on;
    app.light.turbo = turbo;
    app.light.blocked_hint = if smart_on {
        "智能转速开启中，灯光由固件温控灯效接管".to_string()
    } else if turbo {
        "超频挡使用超频专用灯效，切换到其他挡位后可调灯光".to_string()
    } else {
        String::new()
    };
    app.light.dragging = false;
    app.light.hover = None;
    app.light.pressed = None;
    app.light.status = if !app.light.blocked_hint.is_empty() {
        app.light.blocked_hint.clone()
    } else if !rgb_on {
        "灯光当前是关闭状态".to_string()
    } else {
        String::new()
    };
    app.light.visible = true;

    let hwnd = app.light.hwnd;
    let _ = ShowWindow(hwnd, SW_SHOW);
    let layout = LightLayout::new(app.scale);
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
    resize_light_window(app);
    let _ = SetForegroundWindow(hwnd);
    let _ = InvalidateRect(Some(hwnd), None, false);
}

pub(super) unsafe fn close(app: &mut App) {
    if app.light.hwnd != HWND::default() {
        let _ = ShowWindow(app.light.hwnd, SW_HIDE);
    }
    app.light.visible = false;
    app.light.dragging = false;
    app.light.hover = None;
    app.light.pressed = None;
}

unsafe fn create_window(app: &mut App) -> Result<(), String> {
    let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
        .map_err(|e| format!("GetModuleHandleW: {e}"))?;
    let class = wide("Bs1CtlLightWnd");
    let cursor = LoadCursorW(None, IDC_ARROW).map_err(|e| format!("LoadCursorW: {e}"))?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: HINSTANCE(hinstance.0),
        hCursor: cursor,
        lpszClassName: pcw(&class),
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        let err = GetLastError();
        if err.0 != 1410 {
            return Err(format!("RegisterClassW(灯光窗口): {err:?}"));
        }
    }
    let layout = LightLayout::new(app.scale);
    let mut rc = rect(0, 0, layout.client_w, layout.client_h);
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
    let exstyle = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0);
    AdjustWindowRectEx(&mut rc, style, false, exstyle)
        .map_err(|e| format!("AdjustWindowRectEx: {e}"))?;
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let screen_w = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
        windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
    );
    let screen_h = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
        windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
    );
    let title = wide(LIGHT_TITLE);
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
    .map_err(|e| format!("CreateWindowExW(灯光窗口): {e}"))?;
    let dark: i32 = 1;
    let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
        hwnd,
        windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
        &dark as *const i32 as *const _,
        std::mem::size_of::<i32>() as u32,
    );
    app.light.hwnd = hwnd;
    // 智能状态可能在窗口开着时变化：定时重绘一次即可。
    SetTimer(Some(hwnd), TIMER_ID, 600, None);
    Ok(())
}

pub(super) unsafe fn resize_light_window(app: &mut App) {
    if app.light.hwnd == HWND::default() {
        return;
    }
    let layout = LightLayout::new(app.scale);
    let mut rc = rect(0, 0, layout.client_w, layout.client_h);
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
    let exstyle = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0);
    if AdjustWindowRectEx(&mut rc, style, false, exstyle).is_ok() {
        let _ = SetWindowPos(
            app.light.hwnd,
            None,
            0,
            0,
            rc.right - rc.left,
            rc.bottom - rc.top,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

// ---------------------------------------------------------------------------
// 命中测试
// ---------------------------------------------------------------------------

fn hit_test(app: &App, layout: &LightLayout, x: i32, y: i32) -> Option<HitTarget> {
    for (i, r) in layout.modes.iter().enumerate() {
        if contains(r, x, y) {
            return Some(HitTarget::Mode(i));
        }
    }
    for (i, r) in layout.swatches.iter().enumerate() {
        if contains(r, x, y) {
            return Some(HitTarget::Swatch(i));
        }
    }
    // 滑杆命中区放大到上下 15px
    let mut slider = layout.slider;
    slider.top -= spx(14.0, app.scale);
    slider.bottom += spx(14.0, app.scale);
    slider.left -= spx(8.0, app.scale);
    slider.right += spx(8.0, app.scale);
    if contains(&slider, x, y) {
        return Some(HitTarget::Slider);
    }
    if contains(&layout.reset_color, x, y) {
        return Some(HitTarget::ResetColor);
    }
    if contains(&layout.cancel, x, y) {
        return Some(HitTarget::Cancel);
    }
    if contains(&layout.apply, x, y) {
        return Some(HitTarget::Apply);
    }
    None
}

fn slider_value(layout: &LightLayout, x: i32) -> u8 {
    let w = (layout.slider.right - layout.slider.left).max(1) as f32;
    let ratio = ((x - layout.slider.left) as f32 / w).clamp(0.0, 1.0);
    // 亮度 1..100（官方滑杆最小值未确认，取 1 保证灯能亮）
    (1.0 + ratio * 99.0).round().clamp(1.0, 100.0) as u8
}

fn apply(app: &mut App) {
    if app.light.smart_on || app.light.turbo {
        app.light.status = app.light.blocked_hint.clone();
        return;
    }
    let settings = app.light.settings();
    app.send(Request::SetLight(settings));
    if settings.mode == RgbMode::Stop {
        app.light.status = "已发送关灯命令".to_string();
    } else {
        app.light.status = format!(
            "已发送：{} · RGB({}, {}, {}) · 亮度 {}%",
            settings.mode.label_zh(),
            settings.color.r,
            settings.color.g,
            settings.color.b,
            settings.brightness
        );
    }
    invalidate_main();
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

pub(super) unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            with_app(|app| {
                if app.light.hwnd == hwnd {
                    paint_buffered(app, hdc);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            with_app(|app| {
                if app.light.hwnd == hwnd && app.light.visible {
                    let (smart_on, turbo) = {
                        let st = app.shared.lock();
                        (st.smart_enabled, matches!(st.gear, Some(Gear::Extreme)))
                    };
                    if smart_on != app.light.smart_on || turbo != app.light.turbo {
                        app.light.smart_on = smart_on;
                        app.light.turbo = turbo;
                        app.light.blocked_hint = if smart_on {
                            "智能转速开启中，灯光由固件温控灯效接管".to_string()
                        } else if turbo {
                            "超频挡使用超频专用灯效，切换到其他挡位后可调灯光".to_string()
                        } else {
                            String::new()
                        };
                        if !app.light.blocked_hint.is_empty() {
                            app.light.status = app.light.blocked_hint.clone();
                        }
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_xy(lparam.0);
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            with_app(|app| {
                if app.light.hwnd != hwnd {
                    return;
                }
                let layout = LightLayout::new(app.scale);
                if app.light.dragging {
                    if !app.light.smart_on && !app.light.turbo && app.light.mode != RgbMode::Stop {
                        app.light.brightness = slider_value(&layout, x);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return;
                }
                let hover = hit_test(app, &layout, x, y);
                if hover != app.light.hover {
                    app.light.hover = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.light.hwnd == hwnd && app.light.hover.is_some() {
                    app.light.hover = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam.0);
            with_app(|app| {
                if app.light.hwnd != hwnd {
                    return;
                }
                let layout = LightLayout::new(app.scale);
                let target = hit_test(app, &layout, x, y);
                if app.light.smart_on || app.light.turbo {
                    // 被智能/超频接管时只允许取消/关闭窗口
                    if matches!(target, Some(HitTarget::Cancel)) {
                        close(app);
                    }
                    return;
                }
                match target {
                    Some(HitTarget::Mode(i)) => {
                        app.light.pressed = target;
                        app.light.mode = RgbMode::UI_MODES[i.min(MODE_COUNT - 1)];
                        app.light.status.clear();
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(HitTarget::Swatch(i)) => {
                        app.light.color = PALETTE[i.min(SWATCH_COUNT - 1)];
                        app.light.status.clear();
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(HitTarget::Slider) => {
                        if app.light.mode != RgbMode::Stop {
                            app.light.dragging = true;
                            let _ = SetCapture(hwnd);
                            app.light.brightness = slider_value(&layout, x);
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    Some(HitTarget::ResetColor) => {
                        app.light.mode = RgbMode::Pure;
                        app.light.color = LightSettings::default().color;
                        app.light.brightness = 100;
                        app.light.status = "已恢复默认灯效（恒亮 · 默认颜色 · 100%），点「应用」生效".to_string();
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    Some(HitTarget::Cancel) => close(app),
                    Some(HitTarget::Apply) => {
                        apply(app);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    None => {}
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            with_app(|app| {
                if app.light.hwnd != hwnd {
                    return;
                }
                if app.light.dragging {
                    app.light.dragging = false;
                    let _ = ReleaseCapture();
                }
                app.light.pressed = None;
                let _ = InvalidateRect(Some(hwnd), None, false);
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u32;
            with_app(|app| match key {
                k if k == VK_ESCAPE.0 as u32 => close(app),
                k if k == VK_RETURN.0 as u32 => {
                    apply(app);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                _ => {}
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut result = LRESULT(0);
            with_app(|app| {
                if app.light.hwnd == hwnd {
                    let blocked = app.light.smart_on || app.light.turbo;
                    let actionable = if blocked {
                        matches!(app.light.hover, Some(HitTarget::Cancel))
                    } else {
                        matches!(
                            app.light.hover,
                            Some(HitTarget::Mode(_))
                                | Some(HitTarget::Swatch(_))
                                | Some(HitTarget::Slider)
                                | Some(HitTarget::ResetColor)
                                | Some(HitTarget::Cancel)
                                | Some(HitTarget::Apply)
                        )
                    };
                    if actionable {
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(
                            LoadCursorW(None, IDC_HAND).ok(),
                        );
                        result = LRESULT(1);
                    }
                }
            });
            result
        }
        WM_CLOSE => {
            with_app(|app| close(app));
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_ID);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn with_app(f: impl FnOnce(&mut App)) {
    let ptr = super::app_ptr();
    if ptr.is_null() {
        return;
    }
    // SAFETY: 窗口过程只在界面线程调用，App 由界面线程持有。
    unsafe { f(&mut *ptr) };
}

// ---------------------------------------------------------------------------
// 绘制
// ---------------------------------------------------------------------------

unsafe fn paint(app: &mut App, hdc: HDC) {
    let scale = app.scale;
    let layout = LightLayout::new(scale);
    let fonts: &Fonts = &app.fonts;
    let light = &app.light;
    let blocked = light.smart_on || light.turbo;
    let mode = light.mode;
    let color = light.color;
    let brightness = light.brightness;
    let hover = light.hover;
    let status = light.status.clone();

    let bg = CreateSolidBrush(colorref(C_BG));
    let full = rect(0, 0, layout.client_w, layout.client_h);
    FillRect(hdc, &full, bg);
    let _ = DeleteObject(HGDIOBJ(bg.0));

    // 背景卡片
    if let Some(painter) = Painter::new(hdc) {
        painter.fill_round_gradient(
            srect(12.0, 8.0, 536.0, 414.0, scale),
            12.0 * scale,
            C_CARD_TOP,
            C_CARD,
        );
    }

    text_out(hdc, "灯光设置", layout.title, fonts.normal, C_TEXT, 0);
    text_out(
        hdc,
        "非智能模式下生效；智能转速开启时灯光由固件温控灯效接管",
        layout.subtitle,
        fonts.tiny,
        C_TEXT3,
        0,
    );
    if blocked {
        if let Some(painter) = Painter::new(hdc) {
            painter.fill_round(layout.warning, 6.0 * scale, C_AMBER_SOFT);
        }
        let warning = format!("提示 · {}", light.blocked_hint);
        text_out(hdc, &warning, layout.warning, fonts.tiny, C_AMBER, 0);
    }

    // 模式按钮
    text_out(hdc, "灯光模式", layout.mode_label, fonts.small, C_TEXT2, 0);
    for (i, r) in layout.modes.iter().enumerate() {
        let m = RgbMode::UI_MODES[i];
        let selected = m == mode;
        let is_hover = matches!(hover, Some(HitTarget::Mode(j)) if j == i);
        let (fill, text_color) = if blocked {
            (C_GRID, C_TEXT3)
        } else if selected {
            (C_ACCENT, C_ACCENT_DARK)
        } else if is_hover {
            (C_BTN_HOVER, C_TEXT)
        } else {
            (C_BTN, C_TEXT2)
        };
        if let Some(painter) = Painter::new(hdc) {
            painter.fill_round(*r, 8.0 * scale, fill);
        }
        text_out(hdc, m.label_zh(), *r, fonts.small, text_color, 1);
    }

    // 颜色
    let color_enabled = !blocked && mode != RgbMode::Stop;
    text_out(
        hdc,
        "灯光颜色",
        layout.color_label,
        fonts.small,
        if color_enabled { C_TEXT2 } else { C_TEXT3 },
        0,
    );
    for (i, r) in layout.swatches.iter().enumerate() {
        let c = PALETTE[i];
        let selected = c == color;
        let is_hover = matches!(hover, Some(HitTarget::Swatch(j)) if j == i);
        let radius = 14.0 * scale;
        if let Some(painter) = Painter::new(hdc) {
            let cx = (r.left + r.right) / 2;
            let cy = (r.top + r.bottom) / 2;
            let fill = if color_enabled {
                0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32
            } else {
                0xFF3A3A3A
            };
            if color_enabled && (selected || is_hover) {
                let ring = if selected { C_ACCENT } else { C_ACCENT_HOVER };
                painter.fill_circle(cx, cy, radius + 3.0 * scale, ring);
            }
            painter.fill_circle(cx, cy, radius, fill);
        }
    }

    // 亮度
    let bright_enabled = color_enabled;
    text_out(
        hdc,
        "灯光亮度",
        layout.brightness_label,
        fonts.small,
        if bright_enabled { C_TEXT2 } else { C_TEXT3 },
        0,
    );
    text_out(
        hdc,
        &format!("{brightness}%"),
        layout.brightness_value,
        fonts.small,
        if bright_enabled { C_TEXT } else { C_TEXT3 },
        2,
    );
    let track = layout.slider;
    let mid_y = (track.top + track.bottom) / 2;
    let track_h = spx(10.0, scale);
    let track_rect = rect(
        track.left,
        mid_y - track_h / 2,
        (track.right - track.left).max(1),
        track_h,
    );
    let ratio = (brightness as f32 - 1.0) / 99.0;
    let knob_x = track.left as f32 + ratio * (track.right - track.left) as f32;
    if let Some(painter) = Painter::new(hdc) {
        painter.fill_round(track_rect, track_h as f32 / 2.0, C_BTN);
        if bright_enabled {
            let accent_rect = rect(track.left, mid_y - track_h / 2, (knob_x as i32 - track.left).max(0), track_h);
            painter.fill_round(accent_rect, track_h as f32 / 2.0, C_ACCENT);
        }
        painter.fill_circle(
            knob_x as i32,
            mid_y,
            spx(8.0, scale) as f32,
            if bright_enabled { C_ACCENT } else { 0xFF5A5A5A },
        );
        painter.fill_circle(knob_x as i32, mid_y, spx(4.0, scale) as f32, 0xFF101010);
    }

    text_out(
        hdc,
        "应用后立即写入散热器；恢复默认会重置模式、颜色和亮度",
        layout.hint,
        fonts.tiny,
        C_TEXT3,
        0,
    );
    if !status.is_empty() {
        text_out(
            hdc,
            &status,
            layout.status,
            fonts.tiny,
            if blocked { C_RED } else { C_ACCENT_HOVER },
            0,
        );
    }

    // 底部按钮
    let pressed = app.light.pressed;
    for (r, label, hovered, primary, enabled) in [
        (
            &layout.reset_color,
            "恢复默认",
            !blocked && matches!(hover, Some(HitTarget::ResetColor)),
            false,
            !blocked,
        ),
        (&layout.cancel, "取消", matches!(hover, Some(HitTarget::Cancel)), false, true),
        (
            &layout.apply,
            "应用",
            !blocked && matches!(hover, Some(HitTarget::Apply)),
            true,
            !blocked,
        ),
    ] {
        let fill = if !enabled {
            C_BTN_DISABLED
        } else if primary {
            if pressed == Some(HitTarget::Apply) || hovered {
                C_ACCENT_HOVER
            } else {
                C_ACCENT
            }
        } else if pressed == Some(HitTarget::ResetColor) || pressed == Some(HitTarget::Cancel) || hovered {
            C_BTN_HOVER
        } else {
            C_BTN
        };
        if let Some(painter) = Painter::new(hdc) {
            painter.fill_round(*r, 8.0 * scale, fill);
        }
        let color = if !enabled {
            C_TEXT3
        } else if primary {
            C_ACCENT_DARK
        } else {
            C_TEXT
        };
        text_out(hdc, label, *r, fonts.small, color, 1);
    }
}

/// 供双缓冲使用：把窗口内容画到内存 DC，避免闪烁。
pub(super) unsafe fn paint_buffered(app: &mut App, hdc: HDC) {
    let layout = LightLayout::new(app.scale);
    let mut rc = RECT::default();
    let _ = GetClientRect(app.light.hwnd, &mut rc);
    let mem = CreateCompatibleDC(Some(hdc));
    if mem.is_invalid() {
        paint(app, hdc);
        return;
    }
    let bitmap = CreateCompatibleBitmap(hdc, layout.client_w.max(1), layout.client_h.max(1));
    if bitmap.is_invalid() {
        let _ = DeleteDC(mem);
        paint(app, hdc);
        return;
    }
    let old = windows::Win32::Graphics::Gdi::SelectObject(mem, HGDIOBJ(bitmap.0));
    paint(app, mem);
    let _ = BitBlt(hdc, 0, 0, layout.client_w, layout.client_h, Some(mem), 0, 0, SRCCOPY);
    let _ = windows::Win32::Graphics::Gdi::SelectObject(mem, old);
    let _ = DeleteObject(HGDIOBJ(bitmap.0));
    let _ = DeleteDC(mem);
}
