//! 轻量界面：自绘窗口 + 托盘。
//!
//! 设计目标：不引入任何第三方 UI 框架，发布体积控制在一个 exe 内，同时通过
//! 「自绘 + 抗锯齿 + 设计系统」把观感做到接近 WinUI 3：
//!
//! - 深色分层表面（背景 / 卡片 / 边框），11px 圆角；
//! - GDI+ 抗锯齿绘制圆角矩形、胶囊开关、圆形滑杆拇指；
//! - GDI ClearType 绘制中文（微软雅黑 UI），字号/字重分级；
//! - DPI 感知（Per-Monitor V2），整体按 96dpi 逻辑坐标缩放；
//! - Win11 深色标题栏（DWM 属性 20）；
//! - 悬停/按下/选中三态反馈，托盘常驻。
//!
//! 所有控件（挡位按钮、滑杆、开关、按钮）都是命中测试出来的「虚拟控件」，
//! 唯一真正的子窗口是曲线编辑用的 EDIT 输入框。

#![allow(dead_code)]

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    BACKGROUND_MODE, DRAW_TEXT_FORMAT, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION,
    FONT_QUALITY, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::Graphics::GdiPlus::{
    GdipAddPathArc, GdipAddPathLine, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath,
    GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath,
    GdipDeletePen, GdipDrawPath, GdipFillEllipseI, GdipFillPath, GdipFlush, GdipSetSmoothingMode,
    GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, FillModeAlternate, FlushIntentionSync,
    GpBrush, GpGraphics, GpPath, GpPen, GpSolidFill, SmoothingModeAntiAlias, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW, NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowRect,
    GetWindowTextW, HICON, LoadCursorW, LoadIconW, MF_STRING, PostMessageW,
    PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SendMessageW, SetForegroundWindow, SetTimer,
    ShowWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT, IDC_ARROW, IDI_APPLICATION,
    MSG, SW_HIDE, SW_SHOW, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
    WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOVE, WM_NCCREATE,
    WM_PAINT, WM_RBUTTONUP, WM_SETFONT, WM_TIMER, WNDCLASSW, WNDCLASS_STYLES,
    WINDOW_EX_STYLE, WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_SYSMENU, WS_VISIBLE,
};

use crate::autostart;
use crate::config::{AppConfig, LastMode};
use crate::device;
use crate::protocol::Gear;
use crate::sensors::fmt_temp;
use crate::smart::{SmartConfig, DEFAULT_CURVE};
use crate::state::{ConnKind, Request, Shared};

// ---------------------------------------------------------------------------
// 常量：消息 / 控件 ID / 颜色
// ---------------------------------------------------------------------------

const WM_TRAY: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;
const TRAY_UID: u32 = 1;
const CMD_SHOW: usize = 9001;
const CMD_EXIT: usize = 9002;

const ID_NONE: u32 = 0;
const ID_GEAR_BASE: u32 = 1;
const ID_SLIDER: u32 = 10;
const ID_SMART: u32 = 11;
const ID_RGB: u32 = 12;
const ID_POWER: u32 = 13;
const ID_AUTOSTART: u32 = 14;
const ID_APPLY: u32 = 15;
const ID_RECONNECT: u32 = 16;
const ID_EXIT: u32 = 17;

const DT_LEFT: u32 = 0x0000;
const DT_CENTER: u32 = 0x0001;
const DT_RIGHT: u32 = 0x0002;
const DT_VCENTER: u32 = 0x0004;
const DT_SINGLELINE: u32 = 0x0020;
const DT_END_ELLIPSIS: u32 = 0x8000;
const DT_NOPREFIX: u32 = 0x0800;

const C_BG: u32 = 0xFF1B1B1B;
const C_CARD: u32 = 0xFF262626;
const C_BORDER: u32 = 0xFF333333;
const C_TEXT: u32 = 0xFFFFFFFF;
const C_TEXT2: u32 = 0xFFB0B0B0;
const C_TEXT3: u32 = 0xFF8A8A8A;
const C_ACCENT: u32 = 0xFF4CC2FF;
const C_ACCENT_HOVER: u32 = 0xFF6FD0FF;
const C_ACCENT_DARK: u32 = 0xFF08222E;
const C_BTN: u32 = 0xFF303030;
const C_BTN_HOVER: u32 = 0xFF3A3A3A;
const C_BTN_PRESS: u32 = 0xFF2A2A2A;
const C_TRACK: u32 = 0xFF3A3A3A;
const C_RED: u32 = 0xFFFF6B6B;
const C_WHITE: u32 = 0xFFFFFFFF;

const RPM_MIN: u16 = 500;
const RPM_MAX: u16 = 4000;

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pcw(v: &[u16]) -> PCWSTR {
    PCWSTR::from_raw(v.as_ptr())
}

fn colorref(argb: u32) -> COLORREF {
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    COLORREF(r | (g << 8) | (b << 16))
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn center_y(r: &RECT) -> i32 {
    (r.top + r.bottom) / 2
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0 as u32;
    ((v & 0xFFFF) as i32, ((v >> 16) & 0xFFFF) as i32)
}

// ---------------------------------------------------------------------------
// 字体
// ---------------------------------------------------------------------------

struct Fonts {
    tiny: HFONT,
    small: HFONT,
    normal: HFONT,
    medium: HFONT,
    big: HFONT,
    huge: HFONT,
}

impl Fonts {
    unsafe fn new(scale: f32) -> Fonts {
        Fonts {
            tiny: make_font(12.0 * scale, 400),
            small: make_font(14.0 * scale, 400),
            normal: make_font(15.0 * scale, 400),
            medium: make_font(17.0 * scale, 600),
            big: make_font(22.0 * scale, 600),
            huge: make_font(36.0 * scale, 700),
        }
    }

    unsafe fn delete(&self) {
        for f in [
            self.tiny, self.small, self.normal, self.medium, self.big, self.huge,
        ] {
            let _ = DeleteObject(HGDIOBJ(f.0));
        }
    }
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

// ---------------------------------------------------------------------------
// GDI+ 绘制器（RAII：离开作用域时 Flush + 释放 Graphics）
// ---------------------------------------------------------------------------

struct Painter {
    g: *mut GpGraphics,
}

impl Painter {
    fn new(hdc: HDC) -> Option<Painter> {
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

    fn fill_round(&self, r: RECT, radius: f32, argb: u32) {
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

    fn stroke_round(&self, r: RECT, radius: f32, width: f32, argb: u32) {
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

    fn fill_circle(&self, cx: i32, cy: i32, radius: f32, argb: u32) {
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

// ---------------------------------------------------------------------------
// 文字
// ---------------------------------------------------------------------------

unsafe fn text_out(hdc: HDC, text: &str, r: RECT, font: HFONT, argb: u32, align: u32) {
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

// ---------------------------------------------------------------------------
// 布局
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Layout {
    client: RECT,
    status: RECT,
    temp: RECT,
    gear: RECT,
    slider_card: RECT,
    curve: RECT,
    switches: RECT,
    bottom: RECT,
    gear_btns: [RECT; 4],
    slider_track: RECT,
    slider_hit: RECT,
    smart_pill: RECT,
    pills: [RECT; 3],
    apply_btn: RECT,
    reconnect_btn: RECT,
    exit_btn: RECT,
    edit: RECT,
}

impl Default for Layout {
    fn default() -> Self {
        let z = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        Layout {
            client: z,
            status: z,
            temp: z,
            gear: z,
            slider_card: z,
            curve: z,
            switches: z,
            bottom: z,
            gear_btns: [z; 4],
            slider_track: z,
            slider_hit: z,
            smart_pill: z,
            pills: [z; 3],
            apply_btn: z,
            reconnect_btn: z,
            exit_btn: z,
            edit: z,
        }
    }
}

impl Layout {
    fn hit(&self, x: i32, y: i32) -> u32 {
        for (i, r) in self.gear_btns.iter().enumerate() {
            if contains(r, x, y) {
                return ID_GEAR_BASE + i as u32;
            }
        }
        if contains(&self.slider_hit, x, y) {
            return ID_SLIDER;
        }
        if contains(&self.smart_pill, x, y) {
            return ID_SMART;
        }
        for (i, r) in self.pills.iter().enumerate() {
            if contains(r, x, y) {
                return ID_RGB + i as u32;
            }
        }
        if contains(&self.apply_btn, x, y) {
            return ID_APPLY;
        }
        if contains(&self.reconnect_btn, x, y) {
            return ID_RECONNECT;
        }
        if contains(&self.exit_btn, x, y) {
            return ID_EXIT;
        }
        ID_NONE
    }

    fn thumb_x(&self, value: u16) -> i32 {
        let t = &self.slider_track;
        let ratio = ((value.clamp(RPM_MIN, RPM_MAX) as f32 - RPM_MIN as f32)
            / (RPM_MAX - RPM_MIN) as f32)
            .clamp(0.0, 1.0);
        t.left + ((t.right - t.left) as f32 * ratio).round() as i32
    }

    fn value_from_x(&self, x: i32) -> u16 {
        let t = &self.slider_track;
        let w = (t.right - t.left).max(1) as f32;
        let ratio = ((x - t.left) as f32 / w).clamp(0.0, 1.0);
        (RPM_MIN as f32 + ratio * (RPM_MAX - RPM_MIN) as f32).round() as u16
    }

    fn pill_top(r: &RECT) -> RECT {
        *r
    }
}

const CLIENT_W: f32 = 420.0;

fn layout(scale: f32) -> Layout {
    let s = scale;
    let px = |v: f32| (v * s).round() as i32;
    let lr = |x: f32, y: f32, w: f32, h: f32| rect(px(x), px(y), px(w), px(h));

    let pad = 12.0;
    let inner_w = CLIENT_W - 2.0 * pad;
    let mut y = 12.0;

    let status = lr(pad, y, inner_w, 132.0);
    y += 132.0 + 8.0;
    let temp = lr(pad, y, inner_w, 104.0);
    y += 104.0 + 8.0;
    let gear = lr(pad, y, inner_w, 80.0);
    let gear_top = y;
    y += 80.0 + 8.0;
    let slider_card = lr(pad, y, inner_w, 88.0);
    let slider_top = y;
    y += 88.0 + 8.0;
    let curve = lr(pad, y, inner_w, 88.0);
    let curve_top = y;
    y += 88.0 + 8.0;
    let switches = lr(pad, y, inner_w, 48.0);
    let switches_top = y;
    y += 48.0 + 8.0;
    let bottom = lr(pad, y, inner_w, 36.0);

    let gap = 8.0;
    let bw = (inner_w - 3.0 * gap) / 4.0;
    let mut gear_btns = [RECT::default(); 4];
    for (i, slot) in gear_btns.iter_mut().enumerate() {
        *slot = lr(pad + i as f32 * (bw + gap), gear_top + 28.0, bw, 34.0);
    }

    let track = lr(pad + 6.0, slider_top + 54.0, inner_w - 12.0, 8.0);

    let mut pills = [RECT::default(); 3];
    let item_w = inner_w / 3.0;
    for (i, slot) in pills.iter_mut().enumerate() {
        *slot = lr(
            pad + i as f32 * item_w + item_w - 48.0 - 2.0,
            switches_top + 13.0,
            48.0,
            22.0,
        );
    }

    Layout {
        client: rect(0, 0, px(CLIENT_W), px(648.0)),
        status,
        temp,
        gear,
        slider_card,
        curve,
        switches,
        bottom,
        gear_btns,
        slider_track: track,
        slider_hit: lr(pad, slider_top + 34.0, inner_w, 40.0),
        smart_pill: lr(pad + 100.0, temp.top as f32 / s + 40.0, 48.0, 22.0),
        pills,
        apply_btn: lr(pad + 276.0, curve_top + 28.0, 96.0, 26.0),
        reconnect_btn: lr(pad, bottom.top as f32 / s + 3.0, 140.0, 30.0),
        exit_btn: lr(pad + inner_w - 100.0, bottom.top as f32 / s + 3.0, 100.0, 30.0),
        edit: lr(pad, curve_top + 28.0, 264.0, 26.0),
    }
}

// ---------------------------------------------------------------------------
// 视图快照（用来判断是否需要重绘）
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
struct View {
    conn: ConnKind,
    device: String,
    firmware: String,
    current_rpm: u16,
    target_rpm: u16,
    realtime: bool,
    gear: Option<Gear>,
    rgb_on: bool,
    power_on_start: bool,
    smart_enabled: bool,
    smart_available: bool,
    smart_target_rpm: u16,
    cpu: Option<f32>,
    gpu: Option<f32>,
    last_error: String,
}

fn capture(shared: &Shared) -> View {
    let st = shared.lock();
    View {
        conn: st.conn,
        device: st.device.clone(),
        firmware: st.firmware.clone(),
        current_rpm: st.current_rpm,
        target_rpm: st.target_rpm,
        realtime: st.realtime,
        gear: st.gear,
        rgb_on: st.rgb_on,
        power_on_start: st.power_on_start,
        smart_enabled: st.smart_enabled,
        smart_available: st.smart_available,
        smart_target_rpm: st.smart_target_rpm,
        cpu: st.cpu_temp_c,
        gpu: st.gpu_temp_c,
        last_error: st.last_error.clone(),
    }
}

// ---------------------------------------------------------------------------
// 应用上下文
// ---------------------------------------------------------------------------

struct App {
    shared: Arc<Shared>,
    cfg: Arc<Mutex<AppConfig>>,
    requests: Sender<Request>,
    hwnd: HWND,
    hicon: HICON,
    scale: f32,
    token: usize,
    fonts: Fonts,
    bg_brush: HBRUSH,
    edit_brush: HBRUSH,
    lay: Layout,
    hover: u32,
    pressed: u32,
    dragging: bool,
    slider_value: u16,
    curve_edit: HWND,
    tray_added: bool,
    view: View,
    last_slider_send: Instant,
    exit_requested: bool,
    visible: bool,
    win_pos: (i32, i32),
    tray_created_msg: u32,
}

thread_local! {
    static CTX: Cell<*mut App> = const { Cell::new(std::ptr::null_mut()) };
}

impl App {
    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn send(&self, req: Request) {
        let _ = self.requests.send(req);
    }

    fn with_cfg(&self, f: impl FnOnce(&mut AppConfig)) {
        if let Ok(mut cfg) = self.cfg.lock() {
            f(&mut cfg);
            cfg.save();
        }
    }

    fn curve_text(&self) -> String {
        if let Ok(cfg) = self.cfg.lock() {
            match &cfg.smart_curve {
                Some(curve) => SmartConfig::curve_to_string(curve),
                None => SmartConfig::curve_to_string(DEFAULT_CURVE),
            }
        } else {
            SmartConfig::curve_to_string(DEFAULT_CURVE)
        }
    }

    // ---- 状态更新 ----

    fn on_timer(&mut self) {
        self.refresh();
        let view = capture(&self.shared);
        if view != self.view {
            self.view = view;
            self.invalidate();
        }
        if !self.dragging && !self.view.smart_enabled && self.view.realtime {
            let target = self.view.target_rpm.clamp(RPM_MIN, RPM_MAX);
            if target != self.slider_value {
                self.slider_value = target;
                self.invalidate();
            }
        }
    }

    fn refresh(&mut self) {
        // 预留：托盘提示更新等。
    }

    // ---- 鼠标 ----

    fn on_mousemove(&mut self, lparam: LPARAM) {
        let (x, y) = lparam_xy(lparam);
        if self.dragging {
            self.drag_slider(x);
            return;
        }
        let hit = self.lay.hit(x, y);
        if hit != self.hover {
            self.hover = hit;
            self.invalidate();
        }
    }

    fn on_lbuttondown(&mut self, lparam: LPARAM) {
        let (x, y) = lparam_xy(lparam);
        let hit = self.lay.hit(x, y);
        self.pressed = hit;
        match hit {
            ID_GEAR_BASE..=4 => {
                let idx = (hit - ID_GEAR_BASE) as u8;
                if let Some(gear) = Gear::from_index(idx + 1) {
                    self.send(Request::SetGear(gear));
                    self.with_cfg(|cfg| cfg.last_mode = Some(LastMode::Gear(gear)));
                }
            }
            ID_SLIDER => {
                if !self.view.smart_enabled {
                    self.dragging = true;
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                    self.drag_slider(x);
                }
            }
            ID_SMART => {
                self.send(Request::SetSmart(!self.view.smart_enabled));
            }
            ID_RGB => {
                self.send(Request::SetRgb(!self.view.rgb_on));
            }
            ID_POWER => {
                let value = !self.view.power_on_start;
                self.send(Request::SetPowerOnStart(value));
                self.with_cfg(|cfg| cfg.power_on_start = value);
            }
            ID_AUTOSTART => {
                let enabled = !autostart::autostart_enabled();
                if let Err(err) = autostart::set_autostart(enabled) {
                    self.shared.set_error(format!("设置开机自启失败：{err}"));
                }
            }
            ID_APPLY => self.apply_curve(),
            ID_RECONNECT => self.send(Request::Reconnect),
            ID_EXIT => self.exit(),
            _ => {}
        }
        self.invalidate();
    }

    fn on_lbuttonup(&mut self) {
        if self.dragging {
            self.dragging = false;
            let _ = unsafe { ReleaseCapture() };
            let value = self.slider_value;
            self.send(Request::SetRealtimeRpm(value));
            self.with_cfg(|cfg| cfg.last_mode = Some(LastMode::Realtime(value)));
        }
        if self.pressed != ID_NONE {
            self.pressed = ID_NONE;
            self.invalidate();
        }
    }

    fn drag_slider(&mut self, x: i32) {
        let value = self.lay.value_from_x(x);
        if value == self.slider_value {
            return;
        }
        self.slider_value = value;
        self.invalidate();
        if self.last_slider_send.elapsed() >= Duration::from_millis(120) {
            self.last_slider_send = Instant::now();
            self.send(Request::SetRealtimeRpm(value));
        }
    }

    fn apply_curve(&mut self) {
        let mut buf = vec![0u16; 256];
        let len = unsafe { GetWindowTextW(self.curve_edit, &mut buf) };
        if len <= 0 {
            return;
        }
        let text = String::from_utf16_lossy(&buf[..len as usize]);
        match SmartConfig::parse_curve(&text) {
            Some(curve) => {
                self.with_cfg(|cfg| cfg.smart_curve = Some(curve));
                self.shared.clear_error();
            }
            None => {
                self.shared
                    .set_error("曲线格式无效：请用「温度:转速」并用英文逗号分隔");
            }
        }
        self.invalidate();
    }

    // ---- 窗口 ----

    fn on_move(&mut self) {
        let mut r = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut r).is_ok() {
                self.win_pos = (r.left, r.top);
            }
        }
    }

    fn on_ctlcolor(&self, hdc: HDC) -> LRESULT {
        unsafe {
            SetTextColor(hdc, colorref(0xFFE8E8E8));
            SetBkColor(hdc, colorref(C_CARD));
        }
        LRESULT(self.edit_brush.0 as isize)
    }

    fn toggle_visible(&mut self) {
        if self.visible {
            self.hide_to_tray();
        } else {
            self.show_window();
        }
    }

    fn hide_to_tray(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        self.with_cfg(|cfg| cfg.win_visible = false);
    }

    fn show_window(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.visible = true;
        self.with_cfg(|cfg| cfg.win_visible = true);
    }

    fn show_menu(&mut self) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let show = wide(if self.visible { "隐藏" } else { "显示" });
            let quit = wide("退出");
            let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, pcw(&show));
            let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, pcw(&quit));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                Some(0),
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(Some(self.hwnd), 0, WPARAM(0), LPARAM(0));
        }
    }

    fn exit(&mut self) {
        if self.exit_requested {
            return;
        }
        self.exit_requested = true;
        self.send(Request::Shutdown);
        self.with_cfg(|cfg| {
            cfg.win_x = self.win_pos.0;
            cfg.win_y = self.win_pos.1;
        });
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    // ---- 绘制 ----

    fn on_paint(&mut self) {
        let mut ps = PAINTSTRUCT::default();
        unsafe {
            let hdc = BeginPaint(self.hwnd, &mut ps);
            self.draw(hdc);
            let _ = EndPaint(self.hwnd, &ps);
        }
    }

    fn draw(&self, hdc: HDC) {
        let lay = &self.lay;
        let s = self.scale;

        unsafe {
            FillRect(hdc, &lay.client, self.bg_brush);
        }

        if let Some(p) = Painter::new(hdc) {
            for r in [
                lay.status,
                lay.temp,
                lay.gear,
                lay.slider_card,
                lay.curve,
                lay.switches,
            ] {
                p.fill_round(r, 10.0 * s, C_CARD);
                p.stroke_round(r, 10.0 * s, 1.0 * s, C_BORDER);
            }

            // 状态指示点
            let dot_color = match self.view.conn {
                ConnKind::Hid | ConnKind::Ble => C_ACCENT,
                ConnKind::Connecting => 0xFFE0A030,
                ConnKind::Off => 0xFF666666,
            };
            p.fill_circle(
                lay.status.left + (52.0 * s) as i32,
                lay.status.top + (21.0 * s) as i32,
                4.0 * s,
                dot_color,
            );

            // 挡位按钮
            for (i, r) in lay.gear_btns.iter().enumerate() {
                let id = ID_GEAR_BASE + i as u32;
                let selected = self.view.gear == Gear::from_index(i as u8 + 1);
                let fill = if selected {
                    C_ACCENT
                } else if self.pressed == id {
                    C_BTN_PRESS
                } else if self.hover == id {
                    C_BTN_HOVER
                } else {
                    C_BTN
                };
                p.fill_round(*r, 8.0 * s, fill);
            }

            // 滑杆
            let smart = self.view.smart_enabled;
            let dim = smart || !self.view.realtime;
            let track_color = if dim { 0xFF2E2E2E } else { C_TRACK };
            p.fill_round(lay.slider_track, 4.0 * s, track_color);
            let thumb_x = lay.thumb_x(self.slider_value);
            if !dim && thumb_x > lay.slider_track.left {
                let filled = RECT {
                    left: lay.slider_track.left,
                    right: thumb_x,
                    top: lay.slider_track.top,
                    bottom: lay.slider_track.bottom,
                };
                p.fill_round(filled, 4.0 * s, C_ACCENT);
            }
            let thumb_color = if dim {
                0xFF555555
            } else if self.hover == ID_SLIDER || self.dragging {
                C_ACCENT_HOVER
            } else {
                C_ACCENT
            };
            p.fill_circle(thumb_x, center_y(&lay.slider_track), 9.0 * s, thumb_color);
            p.fill_circle(thumb_x, center_y(&lay.slider_track), 3.5 * s, C_BG);

            // 智能开关
            pill(
                &p,
                lay.smart_pill,
                self.view.smart_enabled && self.view.smart_available,
                s,
                self.hover == ID_SMART,
            );
            let autostart_on = autostart::autostart_enabled();
            for (i, r) in lay.pills.iter().enumerate() {
                let on = match i {
                    0 => self.view.rgb_on,
                    1 => self.view.power_on_start,
                    _ => autostart_on,
                };
                pill(&p, *r, on, s, self.hover == ID_RGB + i as u32);
            }

            // 按钮
            for (r, id) in [
                (lay.apply_btn, ID_APPLY),
                (lay.reconnect_btn, ID_RECONNECT),
                (lay.exit_btn, ID_EXIT),
            ] {
                let fill = if self.pressed == id {
                    C_BTN_PRESS
                } else if self.hover == id {
                    C_BTN_HOVER
                } else {
                    C_BTN
                };
                p.fill_round(r, 8.0 * s, fill);
            }
        }

        unsafe {
            self.draw_texts(hdc);
        }
    }

    unsafe fn draw_texts(&self, hdc: HDC) {
        let lay = &self.lay;
        let s = self.scale;
        let f = &self.fonts;
        let px = |v: f32| (v * s).round() as i32;
        let text_rect = |x: i32, y: i32, w: i32, h: i32| rect(x, y, w, h);
        let _ = s;
        let _ = px;

        // ---------- 状态卡 ----------
        let l = lay.status.left + px(14.0);
        let r = lay.status.right - px(14.0);
        let t = lay.status.top;
        text_out(hdc, "状态", text_rect(l, t + px(10.0), px(44.0), px(20.0)), f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            self.view.conn.label_zh(),
            text_rect(l + px(64.0), t + px(9.0), r - l - px(64.0), px(22.0)),
            f.small,
            C_TEXT,
            DT_LEFT,
        );
        let device = if self.view.device.is_empty() {
            "—".to_string()
        } else {
            self.view.device.clone()
        };
        text_out(hdc, &device, text_rect(l, t + px(33.0), px(240.0), px(18.0)), f.small, C_TEXT2, DT_LEFT);
        if !self.view.firmware.is_empty() {
            text_out(
                hdc,
                &format!("固件 {}", self.view.firmware),
                text_rect(r - px(180.0), t + px(34.0), px(180.0), px(16.0)),
                f.tiny,
                C_TEXT3,
                DT_RIGHT,
            );
        }
        text_out(
            hdc,
            &format!("{}", self.view.current_rpm),
            text_rect(l, t + px(52.0), px(200.0), px(42.0)),
            f.huge,
            C_TEXT,
            DT_LEFT,
        );
        let rpm_w = (self.view.current_rpm.to_string().len() as f32 * 21.5 + 10.0).round() as i32;
        text_out(
            hdc,
            "RPM",
            text_rect(l + rpm_w, t + px(66.0), px(60.0), px(20.0)),
            f.small,
            C_TEXT3,
            DT_LEFT,
        );
        text_out(
            hdc,
            &format!("目标 {} RPM", self.view.target_rpm),
            text_rect(r - px(200.0), t + px(64.0), px(200.0), px(20.0)),
            f.small,
            C_TEXT2,
            DT_RIGHT,
        );
        let mode = if self.view.smart_enabled {
            format!("模式：智能转速（目标 {} RPM）", self.view.smart_target_rpm)
        } else if self.view.realtime {
            "模式：实时转速（手动）".to_string()
        } else if let Some(gear) = self.view.gear {
            format!("模式：固定挡位 · {}", gear.name_zh())
        } else {
            "模式：—".to_string()
        };
        text_out(hdc, &mode, text_rect(l, t + px(96.0), r - l, px(18.0)), f.small, C_TEXT2, DT_LEFT);
        if !self.view.last_error.is_empty() {
            text_out(
                hdc,
                &self.view.last_error,
                text_rect(l, t + px(113.0), r - l, px(16.0)),
                f.tiny,
                C_RED,
                DT_LEFT,
            );
        }

        // ---------- 温度 / 智能卡 ----------
        let tl = lay.temp.left + px(14.0);
        let tt = lay.temp.top;
        let tr = lay.temp.right - px(14.0);
        text_out(hdc, "CPU", text_rect(tl, tt + px(9.0), px(34.0), px(16.0)), f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            &fmt_temp(self.view.cpu),
            text_rect(tl + px(38.0), tt + px(4.0), px(140.0), px(28.0)),
            f.big,
            C_TEXT,
            DT_LEFT,
        );
        let half = (tr - tl) / 2;
        text_out(
            hdc,
            "GPU",
            text_rect(tl + half, tt + px(9.0), px(34.0), px(16.0)),
            f.tiny,
            C_TEXT3,
            DT_LEFT,
        );
        text_out(
            hdc,
            &fmt_temp(self.view.gpu),
            text_rect(tl + half + px(38.0), tt + px(4.0), px(140.0), px(28.0)),
            f.big,
            C_TEXT,
            DT_LEFT,
        );

        text_out(hdc, "智能转速", text_rect(tl, tt + px(44.0), px(90.0), px(20.0)), f.normal, C_TEXT, DT_LEFT);
        let smart_status: (String, u32) = if !self.view.smart_available {
            ("温度传感器不可用".to_string(), C_TEXT3)
        } else if self.view.smart_enabled {
            (format!("目标 {} RPM", self.view.smart_target_rpm), C_ACCENT)
        } else {
            ("已关闭".to_string(), C_TEXT3)
        };
        let curve_summary = format!("曲线：{}", self.curve_text());
        text_out(
            hdc,
            &smart_status.0,
            text_rect(lay.smart_pill.right + px(10.0), tt + px(40.0), tr - lay.smart_pill.right - px(10.0), px(20.0)),
            f.small,
            smart_status.1,
            DT_RIGHT,
        );
        text_out(
            hdc,
            &curve_summary,
            text_rect(tl, tt + px(76.0), tr - tl, px(16.0)),
            f.tiny,
            C_TEXT3,
            DT_LEFT,
        );

        // ---------- 固定挡位卡 ----------
        let gl = lay.gear.left + px(14.0);
        let gt = lay.gear.top;
        text_out(hdc, "固定挡位", text_rect(gl, gt + px(8.0), px(120.0), px(18.0)), f.small, C_TEXT2, DT_LEFT);
        let gear_names = ["静音", "标准", "强劲", "超频"];
        for (i, name) in gear_names.iter().enumerate() {
            let r = lay.gear_btns[i];
            let selected = self.view.gear == Gear::from_index(i as u8 + 1);
            let color = if selected { C_ACCENT_DARK } else { C_TEXT };
            text_out(hdc, name, r, f.normal, color, DT_CENTER);
        }

        // ---------- 手动转速卡 ----------
        let sl = lay.slider_card.left + px(14.0);
        let st = lay.slider_card.top;
        let sr = lay.slider_card.right - px(14.0);
        let smart_on = self.view.smart_enabled || !self.view.realtime;
        text_out(
            hdc,
            "手动转速",
            text_rect(sl, st + px(8.0), px(120.0), px(18.0)),
            f.small,
            if smart_on { C_TEXT3 } else { C_TEXT2 },
            DT_LEFT,
        );
        text_out(
            hdc,
            &format!("{} RPM", self.slider_value),
            text_rect(sr - px(160.0), st + px(6.0), px(160.0), px(20.0)),
            f.normal,
            if smart_on { C_TEXT3 } else { C_TEXT },
            DT_RIGHT,
        );

        // ---------- 曲线卡 ----------
        let cl = lay.curve.left + px(14.0);
        let ct = lay.curve.top;
        let cr = lay.curve.right - px(14.0);
        text_out(
            hdc,
            "智能曲线（温度:转速，逗号分隔）",
            text_rect(cl, ct + px(8.0), cr - cl, px(16.0)),
            f.tiny,
            C_TEXT3,
            DT_LEFT,
        );
        text_out(
            hdc,
            "例：30:1200,50:1700,70:2400,90:3200",
            text_rect(cl, ct + px(62.0), cr - cl, px(16.0)),
            f.tiny,
            C_TEXT3,
            DT_LEFT,
        );
        text_out(
            hdc,
            "应用",
            lay.apply_btn,
            f.small,
            if self.hover == ID_APPLY { C_TEXT } else { C_TEXT2 },
            DT_CENTER,
        );

        // ---------- 开关卡 ----------
        let sw_names = ["灯光", "通电自启", "开机自启"];
        let sw_left = lay.switches.left;
        let sw_top = lay.switches.top;
        let item_w = (lay.switches.right - lay.switches.left) / 3;
        for (i, name) in sw_names.iter().enumerate() {
            let x = sw_left + item_w * i as i32 + px(14.0);
            text_out(
                hdc,
                name,
                text_rect(x, sw_top + px(9.0), item_w - px(70.0), px(20.0)),
                f.normal,
                C_TEXT,
                DT_LEFT,
            );
        }

        // ---------- 底部按钮 ----------
        text_out(hdc, "重新连接", lay.reconnect_btn, f.small, C_TEXT2, DT_CENTER);
        text_out(hdc, "退出", lay.exit_btn, f.small, C_TEXT2, DT_CENTER);
    }
}

fn pill(p: &Painter, r: RECT, on: bool, scale: f32, hover: bool) {
    let bg = if on {
        if hover {
            C_ACCENT_HOVER
        } else {
            C_ACCENT
        }
    } else if hover {
        0xFF444444
    } else {
        C_TRACK
    };
    p.fill_round(r, (r.bottom - r.top) as f32 / 2.0, bg);
    let d = (r.bottom - r.top) as f32 - 6.0 * scale;
    let cx = if on {
        r.right as f32 - 3.0 * scale - d / 2.0
    } else {
        r.left as f32 + 3.0 * scale + d / 2.0
    };
    p.fill_circle(cx as i32, center_y(&r), d / 2.0, C_WHITE);
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = CTX.with(|c| c.get());
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            app.on_paint();
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID {
                app.on_timer();
            }
            LRESULT(0)
        }
        WM_MOVE => {
            app.on_move();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            app.on_lbuttondown(lparam);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            app.on_mousemove(lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            app.on_lbuttonup();
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            app.show_menu();
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as usize;
            if (lparam.0 >> 16) == 0 {
                match cmd {
                    CMD_SHOW => app.toggle_visible(),
                    CMD_EXIT => app.exit(),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            app.on_ctlcolor(hdc)
        }
        WM_TRAY => {
            match lparam.0 as u32 {
                0x0202 => app.toggle_visible(), // WM_LBUTTONUP
                0x0205 => app.show_menu(),      // WM_RBUTTONUP
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            app.hide_to_tray();
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCCREATE => DefWindowProcW(hwnd, msg, wparam, lparam),
        _ => {
            if app.tray_created_msg != 0 && msg == app.tray_created_msg {
                add_tray(app);
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 托盘
// ---------------------------------------------------------------------------

fn tray_data(app: &App) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = app.hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0);
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app.hicon;
    let tip = wide("Flydigi BS1 散热器");
    for (dst, src) in nid.szTip.iter_mut().zip(tip.iter()) {
        *dst = *src;
    }
    nid
}

fn add_tray(app: &mut App) {
    let nid = tray_data(app);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
    app.tray_added = true;
}

fn remove_tray(app: &mut App) {
    if !app.tray_added {
        return;
    }
    let nid = tray_data(app);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
    app.tray_added = false;
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

pub fn run(cfg: Arc<Mutex<AppConfig>>, start_hidden: bool) -> i32 {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let dpi = unsafe { GetDpiForSystem() } as f32;
    let scale = (dpi / 96.0).clamp(1.0, 3.0);

    // GDI+
    let mut token: usize = 0;
    let input = GdiplusStartupInput {
        GdiplusVersion: 1,
        ..Default::default()
    };
    let status = unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) };
    if status.0 != 0 {
        // 极端情况下（GDI+ 不可用）退回提示并退出。
        return 1;
    }

    let shared = Shared::new();
    let worker = device::spawn(Arc::clone(&shared), Arc::clone(&cfg));

    let (initial_visible, win_x, win_y) = {
        let c = cfg.lock().unwrap_or_else(|p| p.into_inner());
        (
            c.win_visible && !start_hidden,
            c.win_x,
            c.win_y,
        )
    };

    let fonts = unsafe { Fonts::new(scale) };
    let bg_brush = unsafe { CreateSolidBrush(colorref(C_BG)) };
    let edit_brush = unsafe { CreateSolidBrush(colorref(C_CARD)) };
    let hicon = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };

    let lay = layout(scale);
    let view = capture(&shared);
    let mut app = Box::new(App {
        shared: Arc::clone(&shared),
        cfg: Arc::clone(&cfg),
        requests: worker.requests.clone(),
        hwnd: HWND::default(),
        hicon,
        scale,
        token,
        fonts,
        bg_brush,
        edit_brush,
        lay,
        hover: ID_NONE,
        pressed: ID_NONE,
        dragging: false,
        slider_value: cfg
            .lock()
            .ok()
            .and_then(|c| c.last_mode.map(|m| match m {
                LastMode::Realtime(v) => v.clamp(RPM_MIN, RPM_MAX),
                _ => 0,
            }))
            .filter(|v| *v >= RPM_MIN)
            .unwrap_or(1800),
        curve_edit: HWND::default(),
        tray_added: false,
        view,
        last_slider_send: Instant::now() - Duration::from_secs(1),
        exit_requested: false,
        visible: initial_visible,
        win_pos: (win_x, win_y),
        tray_created_msg: unsafe { RegisterWindowMessageW(pcw(&wide("TaskbarCreated"))) },
    });

    // 注册窗口类
    let hinstance = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
    let class_name = wide("Bs1CtlMainWnd");
    let wc = WNDCLASSW {
        style: WNDCLASS_STYLES(0x0003), // CS_HREDRAW | CS_VREDRAW
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: HINSTANCE(hinstance.0),
        hIcon: hicon,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: bg_brush,
        lpszMenuName: PCWSTR::null(),
        lpszClassName: pcw(&class_name),
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return 2;
    }

    // 窗口尺寸
    let mut wr = lay.client;
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);
    let exstyle = WINDOW_EX_STYLE(0);
    let _ = unsafe { AdjustWindowRectEx(&mut wr, style, false, exstyle) };
    let win_w = wr.right - wr.left;
    let win_h = wr.bottom - wr.top;
    let (x, y) = if win_x != i32::MIN && win_y != i32::MIN {
        (win_x, win_y)
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let title = wide("BS1 散热器");
    let hwnd = match unsafe {
        CreateWindowExW(
            exstyle,
            pcw(&class_name),
            pcw(&title),
            style,
            x,
            y,
            win_w,
            win_h,
            None,
            None,
            Some(HINSTANCE(hinstance.0)),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(_) => return 3,
    };
    app.hwnd = hwnd;
    app.lay = layout(scale);
    app.win_pos = if x == CW_USEDEFAULT { (100, 100) } else { (x, y) };

    CTX.with(|c| c.set(&mut *app as *mut App));

    // 深色标题栏
    unsafe {
        let value: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }

    // 曲线输入框（唯一的真实子控件）
    let edit_class = wide("EDIT");
    let initial_curve = wide(&app.curve_text());
    let edit = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcw(&edit_class),
            pcw(&initial_curve),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0080), // ES_AUTOHSCROLL
            app.lay.edit.left,
            app.lay.edit.top,
            app.lay.edit.right - app.lay.edit.left,
            app.lay.edit.bottom - app.lay.edit.top,
            Some(hwnd),
            None,
            Some(HINSTANCE(hinstance.0)),
            None,
        )
    }
    .unwrap_or_default();
    app.curve_edit = edit;
    unsafe {
        SendMessageW(
            edit,
            WM_SETFONT,
            Some(WPARAM(app.fonts.small.0 as usize)),
            Some(LPARAM(1)),
        );
    }

    add_tray(&mut app);
    unsafe {
        SetTimer(Some(hwnd), TIMER_ID, 300, None);
    }

    if initial_visible {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    } else {
        app.visible = false;
    }

    // 消息循环
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // 收尾
    let _ = app.requests.send(Request::Shutdown);
    remove_tray(&mut app);
    CTX.with(|c| c.set(std::ptr::null_mut()));
    {
        let _ = worker.join.join();
    }
    unsafe {
        let _ = DeleteObject(HGDIOBJ(app.bg_brush.0));
        let _ = DeleteObject(HGDIOBJ(app.edit_brush.0));
        app.fonts.delete();
        GdiplusShutdown(token);
    }
    drop(app);
    msg.wParam.0 as i32
}
