//! 轻量自绘图形界面：主窗口 + 托盘 + 曲线编辑二级窗口。
//!
//! 设计原则：
//! - 零第三方 UI 依赖：Win32 窗口 + GDI+ 自绘 + GDI `DrawTextW` 中文渲染；
//! - 整窗双缓冲绘制（内存 DC → BitBlt），无子窗口，彻底消除闪烁与控件裁切；
//! - 所有界面元素都按 DPI 缩放后的逻辑像素布局，文本先量宽再截断（省略号）。

pub mod curve;
pub mod painter;

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::GdiPlus::{
    GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GdiplusStartupOutput,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, HBRUSH, HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{
    NIF_INFO, NIIF_INFO, NIM_MODIFY,
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ICON_BIG, ICON_SMALL, SW_MINIMIZE, SendMessageW, WM_SETICON,
    AdjustWindowRectEx, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics,
    LoadCursorW, LoadIconW, MSG, MF_STRING, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowPos,
    ShowWindow, TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HICON, IDC_ARROW,
    IDC_HAND, IDI_APPLICATION, SM_CXSCREEN, SM_CYSCREEN, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE,
    SW_SHOW, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_CAPTION,
    WS_MINIMIZEBOX, WS_SYSMENU,
};

use crate::autostart;
use crate::config::{AppConfig, LastMode};
use crate::device::{self, WorkerHandle};
use crate::protocol::Gear;
use crate::state::{ConnKind, Request, Shared, UiState};

use painter::{
    center_y, colorref, contains, lparam_xy, pcw, rect, srect, spx, text_out, text_width, wide, Fonts,
    Painter,
    C_ACCENT, C_ACCENT_DARK, C_ACCENT_HOVER, C_AMBER, C_BG, C_BORDER, C_BTN, C_BTN_HOVER,
    C_CARD, C_GRID, C_RED, C_TEXT, C_TEXT2, C_TEXT3, C_TRACK, DT_CENTER, DT_LEFT, DT_RIGHT,
};

pub const WINDOW_TITLE: &str = "BS1 散热器";
/// 窗口类名（单实例检测用）。
pub const WINDOW_CLASS: &str = "Bs1CtlMainWnd";
/// 嵌入的图标资源 ID（assets/app.rc）。
const APP_ICON_ID: u16 = 1;
const WM_TRAY: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;
const TRAY_UID: u32 = 1;
const CMD_SHOW: usize = 9001;
const CMD_EXIT: usize = 9002;

const GEARS: [Gear; 4] = [Gear::Quiet, Gear::Standard, Gear::Performance, Gear::Extreme];
const UI_MIN_RPM: i32 = 500;
const UI_MAX_RPM: i32 = 4000;

// 控件 id（用于 hover / press 状态）
const ID_GEAR0: u32 = 1;
const ID_SLIDER: u32 = 10;
const ID_SMART: u32 = 11;
const ID_RGB: u32 = 12;
const ID_POWER: u32 = 13;
const ID_AUTOSTART: u32 = 14;
const ID_EDIT_CURVE: u32 = 15;
const ID_RECONNECT: u32 = 16;
const ID_EXIT: u32 = 17;

thread_local! {
    static CTX: Cell<*mut App> = const { Cell::new(std::ptr::null_mut()) };
}

/// 调试日志：设置环境变量 BS1CTL_DEBUG 后写入 %TEMP%\bs1ctl-ui.log。
fn debug_log(msg: &str) {
    if std::env::var_os("BS1CTL_DEBUG").is_none() {
        return;
    }
    use std::io::Write;
    let path = std::env::temp_dir().join("bs1ctl-ui.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// 把文案写入固定长度的宽字符数组（如 szTip / szInfo）。
fn fill_wide(dst: &mut [u16], s: &str) {
    let w = wide(s);
    let n = w.len().min(dst.len());
    dst[..n].copy_from_slice(&w[..n]);
}

/// 当前 App 指针（供窗口过程访问）。
pub(crate) fn app_ptr() -> *mut App {
    CTX.with(|c| c.get())
}

/// 让主窗口重绘（例如曲线应用之后）。
pub(crate) fn invalidate_main() {
    let ptr = app_ptr();
    if ptr.is_null() {
        return;
    }
    let app = unsafe { &mut *ptr };
    if app.hwnd != HWND::default() {
        unsafe {
            let _ = InvalidateRect(Some(app.hwnd), None, false);
        }
    }
}

// ---------------------------------------------------------------------------
// 视图快照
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
    cpu_temp_c: Option<f32>,
    gpu_temp_c: Option<f32>,
    last_error: String,
}

impl Default for View {
    fn default() -> View {
        View {
            conn: ConnKind::Off,
            device: String::new(),
            firmware: String::new(),
            current_rpm: 0,
            target_rpm: 0,
            realtime: false,
            gear: None,
            rgb_on: false,
            power_on_start: false,
            smart_enabled: false,
            smart_available: false,
            smart_target_rpm: 0,
            cpu_temp_c: None,
            gpu_temp_c: None,
            last_error: String::new(),
        }
    }
}

impl View {
    fn capture(state: &UiState) -> View {
        View {
            conn: state.conn,
            device: state.device.clone(),
            firmware: state.firmware.clone(),
            current_rpm: state.current_rpm,
            target_rpm: state.target_rpm,
            realtime: state.realtime,
            gear: state.gear,
            rgb_on: state.rgb_on,
            power_on_start: state.power_on_start,
            smart_enabled: state.smart_enabled,
            smart_available: state.smart_available,
            smart_target_rpm: state.smart_target_rpm,
            cpu_temp_c: state.cpu_temp_c,
            gpu_temp_c: state.gpu_temp_c,
            last_error: state.last_error.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// 布局
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Gear(usize),
    Slider,
    Smart,
    Rgb,
    Power,
    Autostart,
    EditCurve,
    Reconnect,
    Exit,
}

struct Layout {
    client_w: i32,
    client_h: i32,
    info: RECT,
    ctrl: RECT,
    // 信息区
    dot: (i32, i32),
    status_value: RECT,
    firmware: RECT,
    device: RECT,
    device_mac: RECT,
    rpm: RECT,
    rpm_unit: (i32, i32),
    mode: RECT,
    target: RECT,
    error: RECT,
    cpu_label: RECT,
    cpu_value: RECT,
    gpu_label: RECT,
    gpu_value: RECT,
    // 控制区
    gear_title: RECT,
    gear_btns: [RECT; 4],
    slider_title: RECT,
    slider_value: RECT,
    track: RECT,
    thumb_r: i32,
    smart_label: RECT,
    smart_pill: RECT,
    sw_label: [RECT; 3],
    sw_pill: [RECT; 3],
    // 曲线编辑按钮（位于智能转速行）
    edit_btn: RECT,
    // 底部
    reconnect: RECT,
    exit: RECT,
}

impl Layout {
    fn new(scale: f32) -> Layout {
        let pad = 12.0;
        let inner = 416.0;
        let client_w = spx(440.0, scale);
        let mut y = pad;
        let card = |h: f32, y: &mut f32| -> RECT {
            let r = srect(pad, *y, inner, h, scale);
            *y += h + 8.0;
            r
        };
        let info = card(210.0, &mut y);
        let ctrl = card(198.0, &mut y);
        let bottom_y = y;
        let client_h = spx(bottom_y + 44.0, scale);
        let cx = |v: f32| pad + v; // 卡片内左边距 12

        // ---- 信息区：状态 / 设备 / 转速 / 温度 / 模式 ----
        // 统一 12px 行距 + 14px 上下留白；左侧内容除状态圆点外全部从 x=24 起。
        let iy = info.top as f32 / scale;
        let dot = (spx(cx(16.0), scale), spx(iy + 25.0, scale));
        let status_value = srect(cx(30.0), iy + 14.0, 260.0, 20.0, scale);
        let firmware = srect(cx(290.0), iy + 15.0, 114.0, 20.0, scale);
        let device = srect(cx(12.0), iy + 46.0, 392.0, 18.0, scale);
        let device_mac = srect(cx(254.0), iy + 46.0, 150.0, 18.0, scale);
        let rpm = srect(cx(12.0), iy + 76.0, 240.0, 56.0, scale);
        let rpm_unit = (spx(cx(12.0), scale), spx(iy + 93.0, scale));
        let target = srect(cx(254.0), iy + 92.0, 150.0, 26.0, scale);
        let cpu_label = srect(cx(12.0), iy + 143.0, 34.0, 16.0, scale);
        let cpu_value = srect(cx(48.0), iy + 139.0, 140.0, 24.0, scale);
        let gpu_label = srect(cx(208.0), iy + 143.0, 34.0, 16.0, scale);
        let gpu_value = srect(cx(244.0), iy + 139.0, 140.0, 24.0, scale);
        let mode = srect(cx(12.0), iy + 176.0, 392.0, 20.0, scale);
        let error = srect(cx(12.0), iy + 176.0, 392.0, 20.0, scale);

        // ---- 控制区：挡位 / 转速滑杆 / 智能开关 / 系统开关 ----
        let cy = ctrl.top as f32 / scale;
        let gear_title = srect(cx(12.0), cy + 10.0, 200.0, 18.0, scale);
        // 4 个挡位按钮等宽等高，正好铺满内容宽度 392（24 → 416）
        let btn_w = 92.0;
        let btn_gap = 8.0;
        let mut gear_btns = [RECT::default(); 4];
        for (i, slot) in gear_btns.iter_mut().enumerate() {
            *slot = srect(cx(12.0), cy + 32.0, btn_w, 36.0, scale);
            slot.left += spx((btn_w + btn_gap) * i as f32, scale);
            slot.right += spx((btn_w + btn_gap) * i as f32, scale);
        }
        let slider_title = srect(cx(12.0), cy + 80.0, 240.0, 20.0, scale);
        let slider_value = srect(cx(232.0), cy + 78.0, 172.0, 24.0, scale);
        // 滑杆与文字内容左右对齐：24 → 416
        let track = srect(cx(12.0), cy + 106.0, inner - 24.0, 10.0, scale);
        let thumb_r = spx(9.0, scale);
        let smart_label = srect(cx(12.0), cy + 128.0, 100.0, 24.0, scale);
        let smart_pill = srect(cx(84.0), cy + 130.0, 44.0, 22.0, scale);
        let edit_btn = srect(pad + inner - 12.0 - 104.0, cy + 128.0, 104.0, 26.0, scale);
        // 三个系统开关：组宽 = 文字宽 + 8 + 胶囊 42，剩余空间三等分成组间距，
        // 这样三组整体铺满 24..416，组间距一致。
        let sw_label_x = [12.0f32, 141.0, 298.0];
        let sw_pill_x = [48.0f32, 205.0, 362.0];
        let mut sw_label = [RECT::default(); 3];
        let mut sw_pill = [RECT::default(); 3];
        for i in 0..3 {
            sw_label[i] = srect(cx(sw_label_x[i]), cy + 162.0, 80.0, 22.0, scale);
            sw_pill[i] = srect(cx(sw_pill_x[i]), cy + 162.0, 42.0, 22.0, scale);
        }

        // ---- 底部 ----
        let reconnect = srect(pad + 12.0, bottom_y, 150.0, 32.0, scale);
        let exit = srect(pad + inner - 12.0 - 110.0, bottom_y, 110.0, 32.0, scale);

        Layout {
            client_w,
            client_h,
            info,
            ctrl,
            dot,
            status_value,
            firmware,
            device,
            device_mac,
            rpm,
            rpm_unit,
            mode,
            target,
            error,
            cpu_label,
            cpu_value,
            gpu_label,
            gpu_value,
            gear_title,
            gear_btns,
            slider_title,
            slider_value,
            track,
            thumb_r,
            smart_label,
            smart_pill,
            sw_label,
            sw_pill,
            edit_btn,
            reconnect,
            exit,
        }
    }

    fn hit(&self, x: i32, y: i32) -> Hit {
        for (i, r) in self.gear_btns.iter().enumerate() {
            if contains(r, x, y) {
                return Hit::Gear(i);
            }
        }
        if contains(&self.smart_pill, x, y) {
            return Hit::Smart;
        }
        if contains(&self.sw_pill[0], x, y) {
            return Hit::Rgb;
        }
        if contains(&self.sw_pill[1], x, y) {
            return Hit::Power;
        }
        if contains(&self.sw_pill[2], x, y) {
            return Hit::Autostart;
        }
        if contains(&self.edit_btn, x, y) {
            return Hit::EditCurve;
        }
        if contains(&self.reconnect, x, y) {
            return Hit::Reconnect;
        }
        if contains(&self.exit, x, y) {
            return Hit::Exit;
        }
        if contains(&self.track, x, y)
            || (x >= self.track.left - self.thumb_r
                && x <= self.track.right + self.thumb_r
                && y >= self.track.top - self.thumb_r
                && y <= self.track.bottom + self.thumb_r)
        {
            return Hit::Slider;
        }
        Hit::None
    }

    fn control_id(hit: Hit) -> u32 {
        match hit {
            Hit::None => 0,
            Hit::Gear(i) => ID_GEAR0 + i as u32,
            Hit::Slider => ID_SLIDER,
            Hit::Smart => ID_SMART,
            Hit::Rgb => ID_RGB,
            Hit::Power => ID_POWER,
            Hit::Autostart => ID_AUTOSTART,
            Hit::EditCurve => ID_EDIT_CURVE,
            Hit::Reconnect => ID_RECONNECT,
            Hit::Exit => ID_EXIT,
        }
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub(crate) struct App {
    shared: Arc<Shared>,
    cfg: Arc<Mutex<AppConfig>>,
    worker: Option<WorkerHandle>,
    pub(crate) hwnd: HWND,
    hicon: HICON,
    tray_added: bool,
    tray_retries: u8,
    balloon_shown: bool,
    pub(crate) scale: f32,
    pub(crate) fonts: Fonts,
    bg_brush: HBRUSH,
    lay: Layout,
    hover: u32,
    pressed: u32,
    dragging: bool,
    slider_value: i32,
    last_slider_send: Option<Instant>,
    view: View,
    visible: bool,
    exit_requested: bool,
    tray_created_msg: u32,
    pub(crate) curve: curve::CurveState,
}

impl App {
    fn send(&mut self, req: Request) {
        if let Some(worker) = self.worker.as_ref() {
            if worker.requests.send(req).is_err() {
                self.set_error("设备线程已退出");
            }
        }
    }

    pub(crate) fn set_error(&mut self, msg: &str) {
        self.shared.set_error(msg);
    }

    pub(crate) fn load_curve_points(&self) -> Vec<(f32, u16)> {
        let cfg = self.cfg.lock().unwrap();
        cfg.smart_curve
            .clone()
            .unwrap_or_else(|| crate::smart::DEFAULT_CURVE.to_vec())
    }

    pub(crate) fn apply_curve(&mut self, points: &[(f32, u16)]) {
        let mut cfg = self.cfg.lock().unwrap();
        cfg.smart_curve = Some(points.to_vec());
        cfg.save();
        drop(cfg);
        // 让设备线程在下一轮采样中使用新曲线。
        let smart_enabled = self.shared.lock().smart_enabled;
        self.send(Request::SetSmart(smart_enabled));
    }

    fn current_slider_value(&self) -> i32 {
        if self.dragging {
            return self.slider_value;
        }
        let state = self.shared.lock();
        if state.target_rpm > 0 {
            (state.target_rpm as i32).clamp(UI_MIN_RPM, UI_MAX_RPM)
        } else {
            self.slider_value.clamp(UI_MIN_RPM, UI_MAX_RPM)
        }
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

pub fn run(cfg: Arc<Mutex<AppConfig>>, start_hidden: bool) -> i32 {
    unsafe {
        let scale = resolve_scale();
        let mut gdiplus_token: usize = 0;
        let gdiplus_input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        let mut gdiplus_output = GdiplusStartupOutput::default();
        let gdiplus_status = GdiplusStartup(&mut gdiplus_token, &gdiplus_input, &mut gdiplus_output);
        if gdiplus_status.0 != 0 {
            eprintln!("GdiplusStartup 失败: {gdiplus_status:?}");
        }
        let shared = Shared::new();
        let worker = device::spawn(shared.clone(), cfg.clone());

        let mut app = Box::new(App {
            shared: shared.clone(),
            cfg: cfg.clone(),
            worker: Some(worker),
            hwnd: HWND::default(),
            hicon: HICON::default(),
            tray_added: false,
            tray_retries: 0,
            balloon_shown: false,
            scale,
            fonts: Fonts::new(scale),
            bg_brush: CreateSolidBrush(colorref(C_BG)),
            lay: Layout::new(scale),
            hover: 0,
            pressed: 0,
            dragging: false,
            slider_value: 1800,
            last_slider_send: None,
            view: View::default(),
            visible: !start_hidden,
            exit_requested: false,
            tray_created_msg: RegisterWindowMessageW(pcw(&wide("TaskbarCreated"))),
            curve: curve::CurveState::new(),
        });
        CTX.with(|c| c.set(&mut *app as *mut App));

        let hinstance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(err) => {
                eprintln!("GetModuleHandleW 失败: {err}");
                return 1;
            }
        };
        app.hicon = LoadIconW(
            Some(HINSTANCE(hinstance.0)),
            PCWSTR::from_raw(APP_ICON_ID as usize as *const u16),
        )
        .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());

        let class_name = wide("Bs1CtlMainWnd");
        let title = wide(WINDOW_TITLE);
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSW {
            style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(
                CS_HREDRAW.0 | CS_VREDRAW.0,
            ),
            lpfnWndProc: Some(wndproc),
            hInstance: HINSTANCE(hinstance.0),
            hIcon: app.hicon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszClassName: pcw(&class_name),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            let err = GetLastError();
            if err.0 != 1410 {
                eprintln!("RegisterClassW 失败: {err:?}");
                return 1;
            }
        }

        let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);
        let mut rc = rect(0, 0, app.lay.client_w, app.lay.client_h);
        let _ = AdjustWindowRectEx(&mut rc, style, false, WINDOW_EX_STYLE::default());
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        let (mut x, mut y) = {
            let cfg = cfg.lock().unwrap();
            if cfg.win_x != i32::MIN && cfg.win_y != i32::MIN {
                (cfg.win_x, cfg.win_y)
            } else {
                let sw = GetSystemMetrics(SM_CXSCREEN);
                let sh = GetSystemMetrics(SM_CYSCREEN);
                ((sw - win_w) / 2, (sh - win_h) / 2)
            }
        };
        x = x.max(0);
        y = y.max(0);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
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
        ) {
            Ok(h) => h,
            Err(err) => {
                eprintln!("CreateWindowExW 失败: {err}");
                return 1;
            }
        };
        app.hwnd = hwnd;
        CTX.with(|c| c.set(&mut *app as *mut App));
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(app.hicon.0 as isize)),
        );
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(app.hicon.0 as isize)),
        );

        // Win11 深色标题栏
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );

        app.tray_retries = 8;
        app.add_tray();
        let _ = SetTimer(Some(hwnd), TIMER_ID, 300, None);

        if !start_hidden {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        } else if !app.tray_added {
            // 托盘不可用时不能静默隐藏（否则用户无处点开），退化为显示主窗口。
            debug_log("tray: 启动时托盘不可用，改为显示主窗口（--tray 失效）");
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        }

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 == 0 || ret.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if app.exit_requested {
                break;
            }
        }

        // 清理
        app.remove_tray();
        if let Some(worker) = app.worker.take() {
            let _ = worker.requests.send(Request::Shutdown);
            let _ = worker.join.join();
        }
        {
            let cfg = app.cfg.lock().unwrap();
            cfg.save();
        }
        app.fonts.delete();
        let _ = DeleteObject(HGDIOBJ(app.bg_brush.0));
        let _ = DestroyWindow(hwnd);
        if gdiplus_token != 0 {
            GdiplusShutdown(gdiplus_token);
        }
        CTX.with(|c| c.set(std::ptr::null_mut()));
        0
    }
}

unsafe fn resolve_scale() -> f32 {
    if let Ok(raw) = std::env::var("BS1CTL_SCALE") {
        if let Ok(value) = raw.trim().parse::<f32>() {
            if value > 0.5 && value < 4.0 {
                return value;
            }
        }
    }
    let dpi = GetDpiForSystem();
    (dpi as f32 / 96.0).clamp(1.0, 4.0)
}

// ---------------------------------------------------------------------------
// 托盘
// ---------------------------------------------------------------------------

impl App {
    unsafe fn tray_data(&self, flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_UID;
        data.uFlags = flags;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = self.hicon;
        let tip = wide("BS1 散热器控制");
        let n = tip.len().min(data.szTip.len());
        data.szTip[..n].copy_from_slice(&tip[..n]);
        data
    }

    unsafe fn add_tray(&mut self) {
        if self.tray_added {
            return;
        }
        let data = self.tray_data(NIF_MESSAGE | NIF_ICON | NIF_TIP);
        if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            self.tray_added = true;
            self.tray_retries = 0;
            debug_log("tray: NIM_ADD 成功");
        } else {
            self.tray_retries = self.tray_retries.saturating_sub(1);
            let err = windows::Win32::Foundation::GetLastError();
            debug_log(&format!(
                "tray: NIM_ADD 失败 err={} cbSize={} struct={} hwnd={:?} icon={:?}",
                err.0,
                data.cbSize,
                std::mem::size_of::<NOTIFYICONDATAW>(),
                self.hwnd.0,
                self.hicon.0
            ));
        }
    }

    /// 托盘气泡提示（关闭窗口首次收进托盘时提示一次）。
    unsafe fn show_balloon(&mut self, title: &str, text: &str) {
        if !self.tray_added {
            return;
        }
        let mut data = self.tray_data(NIF_INFO);
        data.dwInfoFlags = NIIF_INFO;
        fill_wide(&mut data.szInfoTitle, title);
        fill_wide(&mut data.szInfo, text);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }

    unsafe fn remove_tray(&mut self) {
        if self.tray_added {
            let data = self.tray_data(NIF_MESSAGE | NIF_ICON | NIF_TIP);
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            self.tray_added = false;
        }
    }

    unsafe fn show_main(&mut self, show: bool) {
        if show {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            self.visible = true;
        } else {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            self.visible = false;
        }
    }

    unsafe fn tray_menu(&mut self) {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let show_label = if self.visible { "隐藏主窗口" } else { "显示主窗口" };
        let text = wide(show_label);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_SHOW,
            PCWSTR::from_raw(text.as_ptr()),
        );
        let text = wide("退出");
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_EXIT,
            PCWSTR::from_raw(text.as_ptr()),
        );
        let mut pt = windows::Win32::Foundation::POINT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(self.hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            self.hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }

    fn request_exit(&mut self) {
        self.exit_requested = true;
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

// ---------------------------------------------------------------------------
// 绘制
// ---------------------------------------------------------------------------

impl App {
    unsafe fn on_paint(&mut self) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(self.hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(self.hwnd, &mut client);
        let mem_dc = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, client.right.max(1), client.bottom.max(1));
        if !mem_dc.is_invalid() && !bitmap.is_invalid() {
                let old = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                self.draw(mem_dc);
                let _ = BitBlt(
                    hdc,
                    0,
                    0,
                    self.lay.client_w,
                    self.lay.client_h,
                    Some(mem_dc),
                    0,
                    0,
                    SRCCOPY,
                );
                windows::Win32::Graphics::Gdi::SelectObject(mem_dc, old);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(mem_dc);
        } else {
            self.draw(hdc);
        }
        let _ = EndPaint(self.hwnd, &ps);
    }

    unsafe fn draw(&mut self, hdc: HDC) {
        let scale = self.scale;
        let lay = &self.lay;
        let state = self.shared.lock().clone();

        // 背景
        let full = rect(0, 0, lay.client_w, lay.client_h);
        FillRect(hdc, &full, self.bg_brush);

        let smart_on = state.smart_enabled && state.smart_available;
        let slider_enabled = state.realtime && !smart_on;
        let slider_value = self.current_slider_value().clamp(UI_MIN_RPM, UI_MAX_RPM);
        if let Some(p) = Painter::new(hdc) {
            for card in [lay.info, lay.ctrl] {
                p.fill_round(card, 10.0 * scale, C_CARD);
                p.stroke_round(card, 10.0 * scale, 1.0 * scale, C_BORDER);
            }

            // 状态圆点
            let dot_color = match state.conn {
                ConnKind::Ble | ConnKind::Hid => C_ACCENT,
                ConnKind::Connecting => C_AMBER,
                ConnKind::Off => C_TEXT3,
            };
            p.fill_circle(lay.dot.0, lay.dot.1, 4.0 * scale, dot_color);

            // 挡位按钮
            for (i, r) in lay.gear_btns.iter().enumerate() {
                let gear = GEARS[i];
                let selected = state.gear == Some(gear) && !smart_on;
                let hovered = self.hover == ID_GEAR0 + i as u32;
                p.fill_round(
                    *r,
                    6.0 * scale,
                    if selected {
                        C_ACCENT
                    } else if hovered {
                        C_BTN_HOVER
                    } else {
                        C_BTN
                    },
                );
            }

            // 智能胶囊
            p.fill_round(
                lay.smart_pill,
                (lay.smart_pill.bottom - lay.smart_pill.top) as f32 / 2.0,
                if smart_on { C_ACCENT } else { C_TRACK },
            );
            let knob_x = if smart_on {
                lay.smart_pill.right - spx(11.0, scale)
            } else {
                lay.smart_pill.left + spx(11.0, scale)
            };
            p.fill_circle(
                knob_x,
                center_y(&lay.smart_pill),
                (lay.smart_pill.bottom - lay.smart_pill.top) as f32 / 2.0 - 3.0 * scale,
                0xFFFFFFFF,
            );

            // 开关胶囊（智能模式下灯光开关禁用）
            let switch_on = [
                state.rgb_on,
                state.power_on_start,
                autostart::autostart_enabled(),
            ];
            for (i, r) in lay.sw_pill.iter().enumerate() {
                let disabled = i == 0 && smart_on;
                let on = switch_on[i] && !disabled;
                p.fill_round(
                    *r,
                    (r.bottom - r.top) as f32 / 2.0,
                    if on {
                        C_ACCENT
                    } else if disabled {
                        C_GRID
                    } else {
                        C_TRACK
                    },
                );
                let kx = if on {
                    r.right - spx(10.0, scale)
                } else {
                    r.left + spx(10.0, scale)
                };
                p.fill_circle(
                    kx,
                    center_y(r),
                    (r.bottom - r.top) as f32 / 2.0 - 3.0 * scale,
                    if disabled { 0xFF5A5A5A } else { 0xFFFFFFFF },
                );
            }

            // 底部按钮
            for (r, hover_id, primary) in [
                (&lay.reconnect, ID_RECONNECT, false),
                (&lay.exit, ID_EXIT, true),
            ] {
                let hovered = self.hover == hover_id;
                let pressed = self.pressed == hover_id;
                let color = if primary {
                    if pressed {
                        C_ACCENT_HOVER
                    } else {
                        C_ACCENT
                    }
                } else if pressed || hovered {
                    C_BTN_HOVER
                } else {
                    C_BTN
                };
                p.fill_round(*r, 6.0 * scale, color);
            }

            // 编辑曲线按钮
            {
                let hovered = self.hover == ID_EDIT_CURVE;
                p.fill_round(
                    lay.edit_btn,
                    6.0 * scale,
                    if hovered { C_BTN_HOVER } else { C_BTN },
                );
            }

            // 转速滑杆
            let track_h = (lay.track.bottom - lay.track.top) as f32;
            p.fill_round(lay.track, track_h / 2.0, C_TRACK);
            let ratio = (slider_value - UI_MIN_RPM) as f32 / (UI_MAX_RPM - UI_MIN_RPM) as f32;
            let usable = (lay.track.right - lay.track.left - 2 * lay.thumb_r).max(1) as f32;
            let cx = lay.track.left + lay.thumb_r + (ratio * usable) as i32;
            if slider_enabled {
                p.fill_round(
                    rect(
                        lay.track.left,
                        lay.track.top,
                        (cx - lay.track.left).max(4),
                        lay.track.bottom - lay.track.top,
                    ),
                    track_h / 2.0,
                    C_ACCENT,
                );
            }
            p.fill_circle(
                cx,
                center_y(&lay.track),
                lay.thumb_r as f32,
                if slider_enabled {
                    C_ACCENT_HOVER
                } else {
                    0xFF5A5A5A
                },
            );
        }

        // ---- 文本 ----
        let f = &self.fonts;
        text_out(
            hdc,
            state.conn.label_zh(),
            lay.status_value,
            f.small,
            C_TEXT,
            DT_LEFT,
        );
        if !state.firmware.is_empty() {
            text_out(
                hdc,
                &format!("固件 {}", state.firmware),
                lay.firmware,
                f.tiny,
                C_TEXT3,
                DT_RIGHT,
            );
        }

        let (device_name, device_mac) = split_device(&state.device);
        match state.conn {
            ConnKind::Ble | ConnKind::Hid => {
                text_out(hdc, &device_name, lay.device, f.normal, C_TEXT2, DT_LEFT);
                if !device_mac.is_empty() {
                    text_out(hdc, &device_mac, lay.device_mac, f.tiny, C_TEXT3, DT_RIGHT);
                }
            }
            ConnKind::Connecting => text_out(
                hdc,
                "正在搜索 Flydigi BS1…",
                lay.device,
                f.small,
                C_TEXT3,
                DT_LEFT,
            ),
            ConnKind::Off => text_out(
                hdc,
                "打开散热器并退出官方客户端后自动连接",
                lay.device,
                f.small,
                C_TEXT3,
                DT_LEFT,
            ),
        }

        let rpm_text = if matches!(state.conn, ConnKind::Off) {
            "—".to_string()
        } else {
            state.current_rpm.to_string()
        };
        text_out(hdc, &rpm_text, lay.rpm, f.huge, C_TEXT, DT_LEFT);
        let num_w = text_width(hdc, &rpm_text, f.huge);
        let unit = rect(
            lay.rpm_unit.0 + num_w + spx(8.0, scale),
            lay.rpm_unit.1,
            spx(64.0, scale),
            spx(22.0, scale),
        );
        text_out(hdc, "RPM", unit, f.small, C_TEXT3, DT_LEFT);

        let mode = if smart_on {
            "模式：智能转速".to_string()
        } else if state.realtime {
            "模式：实时转速（手动）".to_string()
        } else if let Some(gear) = state.gear {
            format!("模式：固定挡位 · {}", gear.name_zh())
        } else {
            "模式：—".to_string()
        };
        text_out(
            hdc,
            &format!("目标 {} RPM", state.target_rpm),
            lay.target,
            f.medium,
            C_TEXT2,
            DT_RIGHT,
        );
        if !state.last_error.is_empty() && !matches!(state.conn, ConnKind::Ble | ConnKind::Hid) {
            // 未连上时用整行显示错误原因（比模式信息更有用）
            text_out(hdc, &state.last_error, lay.error, f.small, C_RED, DT_LEFT);
        } else {
            text_out(hdc, &mode, lay.mode, f.small, C_TEXT2, DT_LEFT);
        }

        text_out(hdc, "CPU", lay.cpu_label, f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            &fmt_temp(state.cpu_temp_c),
            lay.cpu_value,
            f.medium,
            C_TEXT,
            DT_LEFT,
        );
        text_out(hdc, "GPU", lay.gpu_label, f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            &fmt_temp(state.gpu_temp_c),
            lay.gpu_value,
            f.medium,
            C_TEXT,
            DT_LEFT,
        );

        text_out(hdc, "固定挡位", lay.gear_title, f.small, C_TEXT2, DT_LEFT);
        for (i, r) in lay.gear_btns.iter().enumerate() {
            let gear = GEARS[i];
            let selected = state.gear == Some(gear) && !smart_on;
            text_out(
                hdc,
                gear.name_zh(),
                *r,
                f.normal,
                if selected { C_ACCENT_DARK } else { C_TEXT },
                DT_CENTER,
            );
        }

        text_out(hdc, "手动转速", lay.slider_title, f.normal, C_TEXT, DT_LEFT);
        text_out(
            hdc,
            &format!("{slider_value} RPM"),
            lay.slider_value,
            f.small,
            if slider_enabled { C_TEXT } else { C_TEXT3 },
            DT_RIGHT,
        );

        text_out(hdc, "智能转速", lay.smart_label, f.normal, C_TEXT, DT_LEFT);

        let sw_labels = ["灯光", "通电自启", "开机自启"];
        for (i, label) in sw_labels.iter().enumerate() {
            let disabled = i == 0 && smart_on;
            text_out(
                hdc,
                label,
                lay.sw_label[i],
                f.normal,
                if disabled { C_TEXT3 } else { C_TEXT },
                DT_LEFT,
            );
        }

        text_out(hdc, "编辑转速曲线", lay.edit_btn, f.small, C_TEXT, DT_CENTER);

        text_out(hdc, "重新连接", lay.reconnect, f.small, C_TEXT, DT_CENTER);
        text_out(hdc, "退出", lay.exit, f.small, C_ACCENT_DARK, DT_CENTER);
    }
}

/// 把 "Flydigi BS1 (00:11:22:33:44:55)" 拆成名称和 MAC。
fn split_device(device: &str) -> (String, String) {
    if let Some(idx) = device.find(" (") {
        if let Some(end) = device.rfind(')') {
            if end > idx + 2 {
                return (
                    device[..idx].trim().to_string(),
                    device[idx + 2..end].trim().to_string(),
                );
            }
        }
    }
    (device.to_string(), String::new())
}

pub(crate) fn fmt_temp(t: Option<f32>) -> String {
    match t {
        Some(t) => format!("{t:.1}°C"),
        None => "--".to_string(),
    }
}

// ---------------------------------------------------------------------------
// 交互
// ---------------------------------------------------------------------------

impl App {
    unsafe fn on_lbutton_down(&mut self, x: i32, y: i32) {
        let hit = self.lay.hit(x, y);
        self.pressed = Layout::control_id(hit);
        match hit {
            Hit::Slider if self.slider_enabled() => {
                self.dragging = true;
                SetCapture(self.hwnd);
                self.update_slider_from_x(x, true);
            }
            _ => {}
        }
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    unsafe fn on_mouse_move(&mut self, x: i32, y: i32) {
        if self.dragging {
            self.update_slider_from_x(x, true);
            return;
        }
        let hit = self.lay.hit(x, y);
        let id = Layout::control_id(hit);
        if id != self.hover {
            self.hover = id;
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        let cursor = match hit {
            Hit::None => IDC_ARROW,
            Hit::Slider if !self.slider_enabled() => IDC_ARROW,
            _ => IDC_HAND,
        };
        if let Ok(c) = LoadCursorW(None, cursor) {
            windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(c));
        }
    }

    unsafe fn on_lbutton_up(&mut self, x: i32, y: i32) {
        if self.dragging {
            self.dragging = false;
            let _ = ReleaseCapture();
            let hit = self.lay.hit(x, y);
            if hit == Hit::Slider {
                self.commit_slider();
            }
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            return;
        }
        let pressed = self.pressed;
        self.pressed = 0;
        let hit = self.lay.hit(x, y);
        let id = Layout::control_id(hit);
        if pressed == id && id != 0 {
            self.activate(hit);
        }
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    fn slider_enabled(&self) -> bool {
        let state = self.shared.lock();
        state.realtime && !(state.smart_enabled && state.smart_available)
    }

    unsafe fn update_slider_from_x(&mut self, x: i32, throttle: bool) {
        let track = self.lay.track;
        let usable = (track.right - track.left - 2 * self.lay.thumb_r).max(1);
        let clamped = (x - track.left - self.lay.thumb_r).clamp(0, usable);
        let ratio = clamped as f32 / usable as f32;
        let value = UI_MIN_RPM + (ratio * (UI_MAX_RPM - UI_MIN_RPM) as f32).round() as i32;
        self.slider_value = value.clamp(UI_MIN_RPM, UI_MAX_RPM);
        let now = Instant::now();
        let should_send = match self.last_slider_send {
            None => true,
            Some(last) => throttle && now.duration_since(last) > Duration::from_millis(120),
        };
        if should_send {
            self.last_slider_send = Some(now);
            self.send(Request::SetRealtimeRpm(self.slider_value as u16));
        }
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    fn commit_slider(&mut self) {
        let value = self.slider_value.clamp(UI_MIN_RPM, UI_MAX_RPM) as u16;
        self.send(Request::SetRealtimeRpm(value));
        let mut cfg = self.cfg.lock().unwrap();
        cfg.last_mode = Some(LastMode::Realtime(value));
        cfg.save();
    }

    unsafe fn activate(&mut self, hit: Hit) {
        match hit {
            Hit::Gear(i) => {
                let gear = GEARS[i];
                {
                    let mut cfg = self.cfg.lock().unwrap();
                    cfg.last_mode = Some(LastMode::Gear(gear));
                    cfg.save();
                }
                self.send(Request::SetGear(gear));
            }
            Hit::Slider => {
                self.commit_slider();
            }
            Hit::Smart => {
                let smart_enabled = self.shared.lock().smart_enabled;
                let next = !smart_enabled;
                self.send(Request::SetSmart(next));
                if !next {
                    // 关闭智能后恢复上次的手动设置。
                    let last_mode = self.cfg.lock().unwrap().last_mode;
                    if let Some(mode) = last_mode {
                        match mode {
                            LastMode::Gear(gear) => self.send(Request::SetGear(gear)),
                            LastMode::Realtime(rpm) => {
                                self.send(Request::SetRealtimeRpm(rpm));
                            }
                        }
                    }
                }
            }
            Hit::Rgb => {
                // 官方在智能模式下强制使用「智能灯效」，灯光开关不可用。
                if self.shared.lock().smart_enabled {
                    return;
                }
                let on = self.shared.lock().rgb_on;
                self.send(Request::SetRgb(!on));
            }
            Hit::Power => {
                let on = self.shared.lock().power_on_start;
                self.send(Request::SetPowerOnStart(!on));
            }
            Hit::Autostart => {
                let enabled = autostart::autostart_enabled();
                match autostart::set_autostart(!enabled) {
                    Ok(()) => {}
                    Err(err) => self.set_error(&err),
                }
            }
            Hit::EditCurve => {
                curve::open(self);
            }
            Hit::Reconnect => {
                self.send(Request::Reconnect);
            }
            Hit::Exit => {
                self.request_exit();
            }
            Hit::None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = app_ptr();
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;
    if app.hwnd == HWND::default() {
        app.hwnd = hwnd;
    }

    match msg {
        WM_PAINT => {
            app.on_paint();
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            if wparam.0 == TIMER_ID {
                let view = {
                    let state = app.shared.lock();
                    View::capture(&state)
                };
                if view != app.view {
                    app.view = view;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                if !app.tray_added && app.tray_retries > 0 {
                    app.add_tray();
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam.0);
            app.on_lbutton_down(x, y);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_xy(lparam.0);
            app.on_lbutton_up(x, y);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_xy(lparam.0);
            app.on_mouse_move(x, y);
            LRESULT(0)
        }
        WM_SETCURSOR => DefWindowProcW(hwnd, msg, wparam, lparam),
        WM_TRAY => {
            match lparam.0 as u32 & 0xFFFF {
                WM_LBUTTONUP => {
                    let visible = app.visible;
                    app.show_main(!visible);
                }
                WM_RBUTTONUP => app.tray_menu(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == CMD_SHOW {
                let visible = app.visible;
                app.show_main(!visible);
            } else if id == CMD_EXIT {
                app.request_exit();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if app.exit_requested {
                app.remove_tray();
                PostQuitMessage(0);
            } else if app.tray_added {
                app.show_main(false);
                if !app.balloon_shown {
                    app.balloon_shown = true;
                    app.show_balloon("BS1 散热器", "已最小化到托盘，点击托盘图标可重新打开");
                }
            } else {
                // 托盘不可用时退化为最小化，避免窗口消失后无法恢复。
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xFFFF) as u32;
            apply_dpi(app, dpi);
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        _ => {
            if msg == app.tray_created_msg && app.tray_created_msg != 0 {
                app.tray_added = false;
                app.add_tray();
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe fn apply_dpi(app: &mut App, dpi: u32) {
    let scale = (dpi as f32 / 96.0).clamp(1.0, 4.0);
    if (scale - app.scale).abs() < 0.01 {
        return;
    }
    let old_fonts = std::mem::replace(&mut app.fonts, Fonts::new(scale));
    old_fonts.delete();
    app.scale = scale;
    app.lay = Layout::new(scale);
    // 主窗口客户区尺寸随缩放变化
    let mut rc = rect(0, 0, app.lay.client_w, app.lay.client_h);
    let style = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);
    let _ = AdjustWindowRectEx(&mut rc, style, false, WINDOW_EX_STYLE::default());
    let _ = SetWindowPos(
        app.hwnd,
        None,
        0,
        0,
        rc.right - rc.left,
        rc.bottom - rc.top,
        SWP_NOMOVE | SWP_NOZORDER | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
    );
    curve::invalidate_curve(app.curve.hwnd);
}

// ---------------------------------------------------------------------------
// 测试辅助
// ---------------------------------------------------------------------------

