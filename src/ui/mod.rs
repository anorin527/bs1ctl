//! 轻量自绘图形界面：主窗口 + 托盘 + 曲线编辑二级窗口。
//!
//! 设计原则：
//! - 零第三方 UI 依赖：Win32 窗口 + GDI+ 自绘 + GDI `DrawTextW` 中文渲染；
//! - 整窗双缓冲绘制（内存 DC → BitBlt），无子窗口，彻底消除闪烁与控件裁切；
//! - 所有界面元素都按 DPI 缩放后的逻辑像素布局，文本先量宽再截断（省略号）。

pub mod curve;
pub mod light;
pub mod painter;

use std::cell::Cell;
use std::sync::{Arc, Mutex};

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
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{
    NIF_INFO, NIIF_INFO, NIM_MODIFY,
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
    NOTIFYICONDATAW,
    NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON,
    AdjustWindowRectEx, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics,
    GetWindowRect, IsIconic, LoadCursorW, LoadIconW, MSG, MF_STRING, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowPos,
    ShowWindow, TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HICON, IDC_ARROW,
    IDC_HAND, IDI_APPLICATION, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE, SW_MINIMIZE, SW_SHOW,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK,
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
    Painter, with_alpha, C_ACCENT, C_ACCENT_DARK, C_ACCENT_HOVER, C_ACCENT_SOFT, C_AMBER,
    C_AMBER_SOFT, C_BG, C_BG_TOP, C_BORDER, C_BTN, C_BTN_DISABLED, C_BTN_HOVER, C_BTN_PRESS,
    C_CARD, C_CARD_TOP, C_CHIP, C_GRID, C_RED, C_RED_SOFT, C_TEXT, C_TEXT2, C_TEXT3, C_TRACK,
    C_TRACK_DISABLED, C_TRACK_HOVER, DT_CENTER, DT_LEFT, DT_RIGHT,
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
/// WM_MOUSELEAVE 在 Windows SDK 的 Controls 头里，WindowsAndMessaging 模块没导出。
const WM_MOUSELEAVE: u32 = 0x02A3;

const GEARS: [Gear; 4] = [Gear::Quiet, Gear::Standard, Gear::Performance, Gear::Extreme];

// 控件 id（用于 hover / press 状态）
const ID_GEAR0: u32 = 1;
const ID_SMART: u32 = 11;
const ID_RGB: u32 = 12;
const ID_POWER: u32 = 13;
const ID_AUTOSTART: u32 = 14;
const ID_EDIT_CURVE: u32 = 15;
const ID_RECONNECT: u32 = 16;
const ID_LIGHT: u32 = 18;
const ID_EXIT: u32 = 17;

thread_local! {
    static CTX: Cell<*mut App> = const { Cell::new(std::ptr::null_mut()) };
}

/// 调试日志：设置环境变量 BS1CTL_DEBUG 后写入 %TEMP%\bs1ctl-ui.log。
/// 托盘问题日志：写到 %LOCALAPPDATA%\Bs1Ctl\tray.log（便于真机排查）。
fn write_tray_log(line: &str) {
    use std::io::Write;
    // 依次尝试：exe 同目录（最可靠）、%LOCALAPPDATA%\Bs1Ctl、%TEMP%。
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("bs1ctl-tray.log"));
        }
    }
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(std::path::PathBuf::from(dir).join("Bs1Ctl").join("tray.log"));
    }
    candidates.push(std::env::temp_dir().join("bs1ctl-tray.log"));
    for path in candidates {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "{line}");
            return;
        }
    }
}

fn debug_log(msg: &str) {
    let force = std::env::var_os("BS1CTL_DEBUG").is_some();
    if !force {
        // 兼容：无环境变量时也写临时日志，便于真机排查（失败静默）。
        if std::env::var_os("BS1CTL_QUIET").is_some() {
            return;
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    None,
    Gear(usize),
    Smart,
    Rgb,
    Power,
    Autostart,
    EditCurve,
    LightSettings,
    Reconnect,
    Exit,
}

struct Layout {
    client_w: i32,
    client_h: i32,
    info: RECT,
    ctrl: RECT,
    // 信息区：状态胶囊 / 设备 / 主读数 / 温度芯片 + 右侧速度表
    dot: (i32, i32),
    status_pill: RECT,
    status_value: RECT,
    firmware: RECT,
    device: RECT,
    rpm: RECT,
    gauge: RECT,
    rpm_unit: (i32, i32),
    mode: RECT,
    target: RECT,
    cpu_chip: RECT,
    gpu_chip: RECT,
    cpu_label: RECT,
    cpu_value: RECT,
    gpu_label: RECT,
    gpu_value: RECT,
    // 控制区：分段挡位 / 智能调速行 / 三个开关
    gear_title: RECT,
    power_info: RECT,
    gear_track: RECT,
    gear_btns: [RECT; 4],
    smart_label: RECT,
    smart_pill: RECT,
    smart_hint: RECT,
    smart_hit: RECT,
    sw_group: [RECT; 3],
    sw_label: [RECT; 3],
    sw_pill: [RECT; 3],
    edit_btn: RECT,
    // 提示条与底部按钮
    notice: RECT,
    reconnect: RECT,
    light_btn: RECT,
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
        let info = card(194.0, &mut y);
        let ctrl = card(148.0, &mut y);
        let notice = srect(28.0, y, 384.0, 24.0, scale);
        let buttons_y = y + 32.0;
        let client_h = spx(buttons_y + 34.0 + 10.0, scale);

        // 两张卡片统一 16px 内边距；所有内容列从 x=28 起到 x=412 止。
        let left = pad + 16.0;
        let content = inner - 32.0;

        // ---- 信息卡 ----
        let iy = info.top as f32 / scale;
        let status_pill = srect(left, iy + 12.0, 146.0, 24.0, scale);
        let dot = (
            spx(left + 14.0, scale),
            spx(iy + 24.0, scale),
        );
        let status_value = srect(left + 25.0, iy + 12.0, 116.0, 24.0, scale);
        let firmware = srect(left + content - 124.0, iy + 12.0, 124.0, 24.0, scale);
        let device = srect(left, iy + 40.0, 280.0, 24.0, scale);
        let rpm = srect(left - 1.0, iy + 62.0, 245.0, 56.0, scale);
        let rpm_unit = (spx(left, scale), spx(iy + 84.0, scale));
        let target = srect(left + content - 136.0, iy + 147.0, 136.0, 24.0, scale);
        let gauge = srect(left + content - 136.0, iy + 29.0, 136.0, 112.0, scale);
        let cpu_chip = srect(left, iy + 126.0, 112.0, 28.0, scale);
        let gpu_chip = srect(left + 120.0, iy + 126.0, 112.0, 28.0, scale);
        let cpu_label = srect(left + 11.0, iy + 126.0, 28.0, 28.0, scale);
        let cpu_value = srect(left + 39.0, iy + 126.0, 68.0, 28.0, scale);
        let gpu_label = srect(left + 131.0, iy + 126.0, 28.0, 28.0, scale);
        let gpu_value = srect(left + 159.0, iy + 126.0, 68.0, 28.0, scale);
        let mode = srect(left, iy + 160.0, 238.0, 22.0, scale);

        // ---- 控制卡 ----
        let cy = ctrl.top as f32 / scale;
        let gear_title = srect(left, cy + 10.0, 180.0, 20.0, scale);
        let power_info = srect(left, cy + 10.0, content, 20.0, scale);
        let gear_track = srect(left - 4.0, cy + 34.0, content + 8.0, 42.0, scale);
        let gear_w = (content - 12.0) / 4.0;
        let mut gear_btns = [RECT::default(); 4];
        for (i, slot) in gear_btns.iter_mut().enumerate() {
            *slot = srect(
                left + (gear_w + 4.0) * i as f32,
                cy + 38.0,
                gear_w,
                34.0,
                scale,
            );
        }
        let smart_label = srect(left, cy + 85.0, 64.0, 28.0, scale);
        let smart_pill = srect(left + 70.0, cy + 87.0, 42.0, 24.0, scale);
        let smart_hint = srect(left + 124.0, cy + 87.0, 142.0, 24.0, scale);
        let smart_hit = srect(left, cy + 83.0, 116.0, 32.0, scale);
        let edit_btn = srect(left + content - 108.0, cy + 85.0, 108.0, 28.0, scale);
        let col_w = content / 3.0;
        let mut sw_group = [RECT::default(); 3];
        let mut sw_label = [RECT::default(); 3];
        let mut sw_pill = [RECT::default(); 3];
        for i in 0..3 {
            let gx = left + col_w * i as f32;
            sw_group[i] = srect(gx, cy + 118.0, col_w, 30.0, scale);
            sw_label[i] = srect(gx, cy + 120.0, col_w - 50.0, 26.0, scale);
            sw_pill[i] = srect(gx + col_w - 46.0, cy + 120.0, 42.0, 24.0, scale);
        }

        // ---- 提示条与底部按钮 ----
        let reconnect = srect(left, buttons_y, 112.0, 34.0, scale);
        let light_btn = srect(left + 120.0, buttons_y, 112.0, 34.0, scale);
        let exit = srect(left + content - 78.0, buttons_y, 78.0, 34.0, scale);

        Layout {
            client_w,
            client_h,
            info,
            ctrl,
            dot,
            status_pill,
            status_value,
            firmware,
            device,
            rpm,
            gauge,
            rpm_unit,
            mode,
            target,
            cpu_chip,
            gpu_chip,
            cpu_label,
            cpu_value,
            gpu_label,
            gpu_value,
            gear_title,
            power_info,
            gear_track,
            gear_btns,
            smart_label,
            smart_pill,
            smart_hint,
            smart_hit,
            sw_group,
            sw_label,
            sw_pill,
            edit_btn,
            notice,
            reconnect,
            light_btn,
            exit,
        }
    }

    fn hit(&self, x: i32, y: i32) -> Hit {
        for (i, r) in self.gear_btns.iter().enumerate() {
            if contains(r, x, y) {
                return Hit::Gear(i);
            }
        }
        if contains(&self.smart_hit, x, y) {
            return Hit::Smart;
        }
        for (i, hit) in [Hit::Rgb, Hit::Power, Hit::Autostart].into_iter().enumerate() {
            if contains(&self.sw_group[i], x, y) {
                return hit;
            }
        }
        if contains(&self.edit_btn, x, y) {
            return Hit::EditCurve;
        }
        if contains(&self.light_btn, x, y) {
            return Hit::LightSettings;
        }
        if contains(&self.reconnect, x, y) {
            return Hit::Reconnect;
        }
        if contains(&self.exit, x, y) {
            return Hit::Exit;
        }
        Hit::None
    }

    fn control_id(hit: Hit) -> u32 {
        match hit {
            Hit::None => 0,
            Hit::Gear(i) => ID_GEAR0 + i as u32,
            Hit::Smart => ID_SMART,
            Hit::Rgb => ID_RGB,
            Hit::Power => ID_POWER,
            Hit::Autostart => ID_AUTOSTART,
            Hit::EditCurve => ID_EDIT_CURVE,
            Hit::LightSettings => ID_LIGHT,
            Hit::Reconnect => ID_RECONNECT,
            Hit::Exit => ID_EXIT,
        }
    }
}

fn is_connected(conn: ConnKind) -> bool {
    matches!(conn, ConnKind::Ble | ConnKind::Hid)
}

/// 「智能调速接管中」只看逻辑开关；温度不可用时由错误提示条说明原因，
/// 仍然允许用户关闭智能开关或编辑曲线。
fn smart_active(state: &UiState) -> bool {
    is_connected(state.conn) && state.smart_enabled
}

/// 虚拟控件是否可操作。不可用时既不显示手型光标，也不触发出错提示。
fn control_enabled(hit: Hit, state: &UiState) -> bool {
    let connected = is_connected(state.conn);
    let smart = smart_active(state);
    let turbo_gear = connected && matches!(state.gear, Some(Gear::Extreme));
    match hit {
        Hit::None => false,
        Hit::Gear(i) => {
            connected && (GEARS.get(i).copied() != Some(Gear::Extreme) || state.turbo_allowed())
        }
        // 传感器不可用时不能开启智能；但已开启的状态仍允许用户点一下关掉它。
        Hit::Smart => connected && (state.smart_available || state.smart_enabled),
        Hit::Rgb => connected && !smart && !turbo_gear,
        Hit::Power => connected,
        Hit::Autostart => true,
        Hit::EditCurve => smart,
        Hit::LightSettings => connected && !smart && !turbo_gear,
        Hit::Reconnect | Hit::Exit => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeTone {
    Error,
    Active,
    Warn,
    Hint,
}

/// 把最常见的底层错误折叠成适合单行提示条的长度；未知错误原样显示。
fn friendly_error(error: &str) -> String {
    if error.contains("未找到 USB 连接的 Flydigi BS1") || error.contains("未发现 Flydigi BS1") {
        "未发现 BS1 · 请打开散热器并退出官方客户端".to_string()
    } else if error.contains("智能控制不可用") {
        "未检测到温度传感器，无法启用智能转速".to_string()
    } else if error.starts_with("超频挡需要") {
        "超频挡需要 9V / 20V 快充供电".to_string()
    } else {
        error.to_string()
    }
}

/// 主窗口提示条始终只占一行：错误优先，其次是当前模式的有用解释。
fn notice_for(state: &UiState) -> (String, NoticeTone) {
    let connected = is_connected(state.conn);
    if !state.last_error.is_empty() {
        return (friendly_error(&state.last_error), NoticeTone::Error);
    }
    if smart_active(state) {
        return (
            "智能调速已接管转速与灯效".to_string(),
            NoticeTone::Active,
        );
    }
    if connected && !state.smart_available {
        return (
            "未检测到温度传感器，无法启用智能转速".to_string(),
            NoticeTone::Warn,
        );
    }
    if connected && matches!(state.gear, Some(Gear::Extreme)) {
        return (
            "超频挡使用专用灯效，切换到其他挡位后可调灯光".to_string(),
            NoticeTone::Warn,
        );
    }
    if connected && !state.turbo_allowed() {
        return (
            "超频挡需要 9V / 20V 快充供电".to_string(),
            NoticeTone::Warn,
        );
    }
    if connected {
        return (
            "关闭窗口后仍会在后台保持连接".to_string(),
            NoticeTone::Hint,
        );
    }
    if state.conn == ConnKind::Connecting {
        return (
            "正在查找 BS1，插线优先，其次蓝牙".to_string(),
            NoticeTone::Hint,
        );
    }
    (
        "打开散热器并退出官方客户端，程序会自动连接".to_string(),
        NoticeTone::Hint,
    )
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub(crate) struct App {
    shared: Arc<Shared>,
    /// 最近一次成功读到的状态快照（锁忙时兜底，避免界面卡住）。
    state_cache: Option<UiState>,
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
    view: View,
    visible: bool,
    exit_requested: bool,
    tray_created_msg: u32,
    pub(crate) curve: curve::CurveState,
    pub(crate) light: light::LightState,
    /// 与官方一致的显示算法：设备实测转速以 100 RPM 为粒度，直接显示会一跳一跳；
    /// 官方在 500ms 后台循环里每轮 push 一次、10 槽平均（≈5 秒窗口），这里同样按 500ms 采样。
    rpm_avg: crate::avg::AvgStack,
    last_avg_input: u16,
    last_avg_push: Option<std::time::Instant>,
    painted_rpm: u16,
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
        // 锁顺序：shared → cfg（工作线程同样先 shared 后 cfg，避免死锁）。
        let power_max = self
            .shared
            .try_lock()
            .map(|s| s.power_max_rpm())
            .unwrap_or(2700);
        let cfg = self.cfg.lock().unwrap();
        cfg.smart_curve
            .clone()
            .unwrap_or_else(|| crate::smart::default_curve(power_max))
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
            state_cache: None,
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
            view: View::default(),
            visible: !start_hidden,
            exit_requested: false,
            tray_created_msg: RegisterWindowMessageW(pcw(&wide("TaskbarCreated"))),
            curve: curve::CurveState::new(),
            light: light::LightState::new(),
            rpm_avg: crate::avg::AvgStack::new(),
            last_avg_input: 0,
            last_avg_push: None,
            painted_rpm: 0,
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
        // 显示器拔掉 / 分辨率缩小 / DPI 改变后，旧的配置坐标可能落在屏幕外。
        // 按「虚拟桌面」边界把窗口夹回可见区域，多显示器负坐标也能保留。
        let (vx, vy, vw, vh) = virtual_screen_bounds();
        x = clamp_axis(x, vx, vw, win_w);
        y = clamp_axis(y, vy, vh, win_h);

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

        // 必须先真正尝试添加托盘，再决定 --tray 是否隐藏窗口。
        // （旧顺序先判断 app.tray_added，此时它必然为 false，--tray 每次都会露出窗口。）
        app.tray_retries = 40;
        app.add_tray();
        let _ = SetTimer(Some(hwnd), TIMER_ID, 100, None);

        if should_show_on_start(start_hidden, app.tray_added) {
            if start_hidden && !app.tray_added {
                // 托盘不可用时不能静默隐藏（否则用户无处点开），退化为显示主窗口。
                debug_log("tray: 启动时托盘不可用，改为显示主窗口（--tray 失效）");
            }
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
            let mut cfg = app.cfg.lock().unwrap();
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr).is_ok() && !IsIconic(hwnd).as_bool() {
                // 配置里一直有 win_x / win_y，但旧代码只读取、从未写回，实际窗口位置
                // 永远停在默认居中位置。退出时把真实位置与可见性写回。
                cfg.win_x = wr.left;
                cfg.win_y = wr.top;
                cfg.win_visible = app.visible;
            }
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

fn virtual_screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

/// 普通启动总是显示窗口；`--tray` 只有在托盘已经真正注册成功时才保持隐藏。
fn should_show_on_start(start_hidden: bool, tray_added: bool) -> bool {
    !start_hidden || !tray_added
}

/// 在一维上把窗口起点夹到 [low, low + total - extent]；窗口比屏幕大时贴左/上边。
fn clamp_axis(pos: i32, low: i32, total: i32, extent: i32) -> i32 {
    let max = low.saturating_add(total.saturating_sub(extent));
    pos.clamp(low, max.max(low))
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
            // 设置 NOTIFYICON_VERSION_4（部分系统需要，否则回调消息参数格式不同）。
            let mut version = data;
            version.Anonymous.uVersion = 4;
            version.uFlags = NOTIFY_ICON_DATA_FLAGS(0);
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &version);
            debug_log("tray: NIM_ADD 成功");
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(std::env::temp_dir().join("bs1ctl-tray.log"))
            {
                use std::io::Write;
                let _ = writeln!(file, "tray: NIM_ADD ok hwnd={:?} icon={:?}", self.hwnd.0, self.hicon.0);
            }
        } else {
            self.tray_retries = self.tray_retries.saturating_sub(1);
            let err = windows::Win32::Foundation::GetLastError();
            let line = format!(
                "tray: NIM_ADD 失败 err={} cbSize={} struct={} hwnd={:?} icon={:?}",
                err.0,
                data.cbSize,
                std::mem::size_of::<NOTIFYICONDATAW>(),
                self.hwnd.0,
                self.hicon.0
            );
            debug_log(&line);
            write_tray_log(&line);
            if self.tray_retries == 0 {
                self.shared.set_error(
                    "托盘图标不可用：关闭窗口会最小化到任务栏（详见 exe 同目录 bs1ctl-tray.log）"
                        .to_string(),
                );
            }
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
        let text = wide("打开界面");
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
        let state = match self.shared.try_lock() {
            Some(guard) => {
                let snapshot = guard.clone();
                self.state_cache = Some(snapshot.clone());
                snapshot
            }
            None => self.state_cache.clone().unwrap_or_default(),
        };

        let connected = is_connected(state.conn);
        let smart_on = smart_active(&state);
        let power_max = state.power_max_rpm().max(1) as f32;
        let hover = self.hover;
        let pressed = self.pressed;
        let (notice_text, notice_tone) = notice_for(&state);

        // 背景
        let full = rect(0, 0, lay.client_w, lay.client_h);
        FillRect(hdc, &full, self.bg_brush);

        if let Some(p) = Painter::new(hdc) {
            // 背景与主信息卡用很轻的竖向渐变拉开层次，控制卡保持干净的实色。
            p.fill_round_gradient(full, 0.0, C_BG_TOP, C_BG);
            p.fill_round_gradient(lay.info, 14.0 * scale, C_CARD_TOP, C_CARD);
            p.stroke_round(lay.info, 14.0 * scale, 1.0 * scale, C_BORDER);
            p.fill_round(lay.ctrl, 14.0 * scale, C_CARD);
            p.stroke_round(lay.ctrl, 14.0 * scale, 1.0 * scale, C_BORDER);

            // ---- 状态胶囊与圆点 ----
            let (pill_bg, dot_color) = match state.conn {
                ConnKind::Ble | ConnKind::Hid => (C_ACCENT_SOFT, C_ACCENT),
                ConnKind::Connecting => (C_AMBER_SOFT, C_AMBER),
                ConnKind::Off => (0x1F7D8FA4, C_TEXT3),
            };
            p.fill_round(lay.status_pill, 12.0 * scale, pill_bg);
            p.fill_circle(
                lay.dot.0,
                lay.dot.1,
                spx(8.0, scale) as f32,
                with_alpha(dot_color, 0x28),
            );
            p.fill_circle(lay.dot.0, lay.dot.1, spx(4.0, scale) as f32, dot_color);

            // ---- 温度芯片底色 ----
            p.fill_round(lay.cpu_chip, 9.0 * scale, C_CHIP);
            p.fill_round(lay.gpu_chip, 9.0 * scale, C_CHIP);

            // ---- 分段式固定挡位 ----
            p.fill_round(lay.gear_track, 14.0 * scale, 0xFF0C141D);
            for (i, r) in lay.gear_btns.iter().enumerate() {
                let id = ID_GEAR0 + i as u32;
                let disabled = !control_enabled(Hit::Gear(i), &state);
                let selected =
                    connected && state.gear == Some(GEARS[i]) && !smart_on && !disabled;
                let hovered = hover == id && !disabled;
                let down = pressed == id && !disabled;
                let fill = if selected {
                    C_ACCENT
                } else if disabled {
                    C_BTN_DISABLED
                } else if down {
                    C_BTN_PRESS
                } else if hovered {
                    C_BTN_HOVER
                } else {
                    C_BTN
                };
                p.fill_round(*r, 9.0 * scale, fill);
            }

            // 挡位与智能/系统开关之间的细分隔线
            p.line(
                lay.ctrl.left + spx(16.0, scale),
                lay.ctrl.top + spx(81.0, scale),
                lay.ctrl.right - spx(16.0, scale),
                lay.ctrl.top + spx(81.0, scale),
                1.0 * scale,
                C_GRID,
            );

            // ---- 右侧速度表 ----
            {
                let g = lay.gauge;
                let cx0 = (g.left + g.right) / 2;
                let cy0 = g.top + spx(60.0, scale);
                let r_arc = spx(52.0, scale) as f32;
                let start = 135.0f32.to_radians();
                let sweep = 270.0f32.to_radians();
                let angle = |v: f32| start + (v / power_max).clamp(0.0, 1.0) * sweep;
                let point = |a: f32, r: f32| -> (i32, i32) {
                    let (s, c) = (a.sin(), a.cos());
                    (
                        cx0 + (r * c).round() as i32,
                        cy0 + (r * s).round() as i32,
                    )
                };
                let mut arc: Vec<(i32, i32)> = Vec::with_capacity(64);
                for i in 0..=56 {
                    let a = start + sweep * (i as f32 / 56.0);
                    arc.push(point(a, r_arc));
                }
                p.polyline(&arc, 6.0 * scale, C_TRACK);
                // 高转区（最后 20%）
                let mut red: Vec<(i32, i32)> = Vec::with_capacity(16);
                for i in 0..=12 {
                    let t = 0.8 + 0.2 * (i as f32 / 12.0);
                    red.push(point(angle(power_max * t), r_arc));
                }
                p.polyline(&red, 6.0 * scale, with_alpha(C_RED, 0xCC));

                // 当前实测转速进度弧（断开时归零，避免残留上一台设备的读数）。
                let cur = if connected {
                    self.rpm_avg.avg() as f32
                } else {
                    0.0
                };
                if cur > 1.0 {
                    let upto = (cur / power_max).clamp(0.0, 1.0);
                    let steps = 40;
                    let mut prog: Vec<(i32, i32)> = Vec::with_capacity(steps + 1);
                    for i in 0..=steps {
                        let t = upto * (i as f32 / steps as f32);
                        prog.push(point(angle(power_max * t), r_arc));
                    }
                    p.polyline(&prog, 11.0 * scale, with_alpha(C_ACCENT, 0x24));
                    p.polyline(&prog, 6.0 * scale, C_ACCENT);
                }

                // 刻度：每 500 一长格，每 250 一短格
                let mut v = 0.0f32;
                while v <= power_max + 0.5 {
                    let a = angle(v);
                    let major = (v / 500.0 - (v / 500.0).round()).abs() < 0.01;
                    let r1 = r_arc - spx(9.0, scale) as f32;
                    let r2 = r1
                        - if major {
                            spx(7.0, scale) as f32
                        } else {
                            spx(4.0, scale) as f32
                        };
                    let (x1, y1) = point(a, r1);
                    let (x2, y2) = point(a, r2);
                    p.line(
                        x1,
                        y1,
                        x2,
                        y2,
                        1.4 * scale,
                        if major { C_TEXT2 } else { C_TEXT3 },
                    );
                    v += 250.0;
                }

                // 指针跟随目标转速；断开时落到零位。当前进度弧仍按实测值绘制。
                let needle_rpm = if !connected {
                    0.0
                } else if state.target_rpm > 0 {
                    state.target_rpm.min(state.power_max_rpm()) as f32
                } else {
                    cur
                };
                let (nx, ny) = point(angle(needle_rpm), r_arc - spx(14.0, scale) as f32);
                p.line(
                    cx0,
                    cy0,
                    nx,
                    ny,
                    2.2 * scale,
                    if connected { C_TEXT } else { C_TEXT3 },
                );
                p.fill_circle(
                    nx,
                    ny,
                    spx(2.7, scale) as f32,
                    if connected { C_ACCENT } else { C_TEXT3 },
                );
                p.fill_circle(cx0, cy0, spx(7.0, scale) as f32, C_CARD);
                p.fill_circle(cx0, cy0, spx(4.2, scale) as f32, C_TEXT);
                p.fill_circle(cx0, cy0, spx(1.7, scale) as f32, C_ACCENT);
            }

            // ---- 智能调速胶囊 ----
            let smart_enabled = control_enabled(Hit::Smart, &state);
            let smart_pill_color = if smart_on {
                if smart_enabled && hover == ID_SMART {
                    C_ACCENT_HOVER
                } else {
                    C_ACCENT
                }
            } else if !smart_enabled {
                C_TRACK_DISABLED
            } else if hover == ID_SMART {
                C_TRACK_HOVER
            } else {
                C_TRACK
            };
            p.fill_round(lay.smart_pill, 12.0 * scale, smart_pill_color);
            let smart_knob_x = if smart_on {
                lay.smart_pill.right - spx(13.0, scale)
            } else {
                lay.smart_pill.left + spx(13.0, scale)
            };
            p.fill_circle(
                smart_knob_x,
                center_y(&lay.smart_pill),
                spx(8.5, scale) as f32,
                if smart_enabled { C_TEXT } else { 0xFF526478 },
            );

            // ---- 「编辑曲线」：开启智能后是轻盈的强调色按钮 ----
            let edit_enabled = control_enabled(Hit::EditCurve, &state);
            let edit_hover = hover == ID_EDIT_CURVE && edit_enabled;
            let edit_down = pressed == ID_EDIT_CURVE && edit_enabled;
            let edit_fill = if !edit_enabled {
                C_BTN_DISABLED
            } else if edit_down {
                with_alpha(C_ACCENT, 0x3D)
            } else if edit_hover {
                with_alpha(C_ACCENT, 0x3D)
            } else {
                C_ACCENT_SOFT
            };
            p.fill_round(lay.edit_btn, 9.0 * scale, edit_fill);
            if edit_enabled {
                p.stroke_round(
                    lay.edit_btn,
                    9.0 * scale,
                    1.0 * scale,
                    if edit_hover { C_ACCENT_HOVER } else { with_alpha(C_ACCENT, 0x99) },
                );
            }

            // ---- 灯光 / 通电自启 / 开机自启 ----
            let switch_on = [
                state.rgb_on,
                state.power_on_start,
                autostart::autostart_enabled(),
            ];
            let switch_hits = [Hit::Rgb, Hit::Power, Hit::Autostart];
            let switch_ids = [ID_RGB, ID_POWER, ID_AUTOSTART];
            for (i, r) in lay.sw_pill.iter().enumerate() {
                let enabled = control_enabled(switch_hits[i], &state);
                let on = switch_on[i] && enabled;
                let hovered = enabled && hover == switch_ids[i];
                let fill = if !enabled {
                    C_TRACK_DISABLED
                } else if on {
                    if hovered {
                        C_ACCENT_HOVER
                    } else {
                        C_ACCENT
                    }
                } else if hovered {
                    C_TRACK_HOVER
                } else {
                    C_TRACK
                };
                p.fill_round(*r, 12.0 * scale, fill);
                let knob_x = if on {
                    r.right - spx(13.0, scale)
                } else {
                    r.left + spx(13.0, scale)
                };
                p.fill_circle(
                    knob_x,
                    center_y(r),
                    spx(8.5, scale) as f32,
                    if enabled { C_TEXT } else { 0xFF526478 },
                );
            }

            // ---- 提示条底色：错误/智能/供电提醒各有色调，普通提示保持轻量 ----
            let notice_bg = match notice_tone {
                NoticeTone::Error => Some(C_RED_SOFT),
                NoticeTone::Active => Some(C_ACCENT_SOFT),
                NoticeTone::Warn => Some(C_AMBER_SOFT),
                NoticeTone::Hint => None,
            };
            if let Some(bg) = notice_bg {
                p.fill_round(lay.notice, 8.0 * scale, bg);
            }
            let notice_dot = match notice_tone {
                NoticeTone::Error => C_RED,
                NoticeTone::Active => C_ACCENT,
                NoticeTone::Warn => C_AMBER,
                NoticeTone::Hint => C_TEXT3,
            };
            p.fill_circle(
                lay.notice.left + spx(12.0, scale),
                center_y(&lay.notice),
                spx(3.2, scale) as f32,
                notice_dot,
            );

            // ---- 底部按钮：三个都是中性样式，强调色只留给选中/开启状态 ----
            for (r, id, enabled) in [
                (&lay.reconnect, ID_RECONNECT, true),
                (
                    &lay.light_btn,
                    ID_LIGHT,
                    control_enabled(Hit::LightSettings, &state),
                ),
                (&lay.exit, ID_EXIT, true),
            ] {
                let hov = hover == id && enabled;
                let down = pressed == id && enabled;
                let fill = if !enabled {
                    C_BTN_DISABLED
                } else if down {
                    C_BTN_PRESS
                } else if hov {
                    C_BTN_HOVER
                } else {
                    C_BTN
                };
                p.fill_round(*r, 9.0 * scale, fill);
            }
        }

        // ---- 文字 ----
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

        let (device_name, _device_mac) = split_device(&state.device);
        match state.conn {
            ConnKind::Ble | ConnKind::Hid => {
                text_out(hdc, &device_name, lay.device, f.normal, C_TEXT, DT_LEFT);
            }
            ConnKind::Connecting => text_out(
                hdc,
                "正在查找 Flydigi BS1…",
                lay.device,
                f.small,
                C_TEXT2,
                DT_LEFT,
            ),
            ConnKind::Off => text_out(
                hdc,
                "Flydigi BS1",
                lay.device,
                f.normal,
                C_TEXT2,
                DT_LEFT,
            ),
        }

        let rpm_text = if connected {
            self.rpm_avg.avg().to_string()
        } else {
            "—".to_string()
        };
        text_out(
            hdc,
            &rpm_text,
            lay.rpm,
            f.huge,
            if connected { C_TEXT } else { C_TEXT2 },
            DT_LEFT,
        );
        let num_w = text_width(hdc, &rpm_text, f.huge);
        let unit = rect(
            lay.rpm_unit.0 + num_w + spx(7.0, scale),
            lay.rpm_unit.1,
            spx(64.0, scale),
            spx(22.0, scale),
        );
        text_out(hdc, "RPM", unit, f.small, C_TEXT3, DT_LEFT);

        let mode = if !connected {
            match state.conn {
                ConnKind::Connecting => "模式：正在连接…".to_string(),
                _ => "模式：等待连接".to_string(),
            }
        } else if smart_on {
            "模式：智能调速".to_string()
        } else if state.realtime {
            "模式：实时转速（手动）".to_string()
        } else if let Some(gear) = state.gear {
            format!("模式：固定挡位 · {}", gear.name_zh())
        } else {
            "模式：—".to_string()
        };
        text_out(
            hdc,
            &mode,
            lay.mode,
            f.small,
            if smart_on { C_ACCENT } else { C_TEXT2 },
            DT_LEFT,
        );

        // 温度芯片
        text_out(hdc, "CPU", lay.cpu_label, f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            &fmt_temp(state.cpu_temp_c),
            lay.cpu_value,
            f.small,
            temp_color(state.cpu_temp_c),
            DT_LEFT,
        );
        text_out(hdc, "GPU", lay.gpu_label, f.tiny, C_TEXT3, DT_LEFT);
        text_out(
            hdc,
            &fmt_temp(state.gpu_temp_c),
            lay.gpu_value,
            f.small,
            temp_color(state.gpu_temp_c),
            DT_LEFT,
        );

        // 速度表刻度数字
        {
            let g = lay.gauge;
            let cx0 = ((g.left + g.right) / 2) as f32;
            let cy0 = g.top as f32 + spx(60.0, scale) as f32;
            let r_arc = spx(52.0, scale) as f32;
            let start = 135.0f32.to_radians();
            let sweep = 270.0f32.to_radians();
            let angle = |v: f32| start + (v / power_max).clamp(0.0, 1.0) * sweep;
            let mut labels: Vec<f32> = Vec::new();
            if power_max >= 1000.0 {
                labels.push(1000.0);
            }
            if power_max >= 2000.0 {
                labels.push(2000.0);
            }
            if !labels.iter().any(|v| (v - power_max).abs() < 1.0) {
                labels.push(power_max);
            }
            let r_label = r_arc - spx(18.0, scale) as f32;
            for v in labels {
                let a = angle(v);
                let x = cx0 + r_label * a.cos() - spx(14.0, scale) as f32;
                let y = cy0 + r_label * a.sin() - spx(7.0, scale) as f32;
                text_out(
                    hdc,
                    &format!("{v:.0}"),
                    rect(x as i32, y as i32, spx(28.0, scale), spx(14.0, scale)),
                    f.tiny,
                    C_TEXT3,
                    DT_CENTER,
                );
            }
        }

        if connected {
            let target_text = if state.target_rpm > 0 {
                format!("目标 {} RPM", state.target_rpm)
            } else {
                "目标 —".to_string()
            };
            text_out(
                hdc,
                &target_text,
                lay.target,
                f.small,
                if smart_on { C_ACCENT } else { C_TEXT2 },
                DT_CENTER,
            );
        }

        text_out(hdc, "固定挡位", lay.gear_title, f.small, C_TEXT2, DT_LEFT);
        if connected {
            text_out(
                hdc,
                &format!(
                    "{} · 最高 {} RPM",
                    state.power_mode.label_zh(),
                    state.power_mode.max_rpm()
                ),
                lay.power_info,
                f.tiny,
                C_TEXT3,
                DT_RIGHT,
            );
        }
        for (i, r) in lay.gear_btns.iter().enumerate() {
            let gear = GEARS[i];
            let disabled = !control_enabled(Hit::Gear(i), &state);
            let selected = connected && state.gear == Some(gear) && !smart_on && !disabled;
            text_out(
                hdc,
                gear.name_zh(),
                *r,
                f.normal,
                if selected {
                    C_ACCENT_DARK
                } else if disabled {
                    C_TEXT3
                } else {
                    C_TEXT
                },
                DT_CENTER,
            );
        }

        let smart_enabled = control_enabled(Hit::Smart, &state);
        text_out(
            hdc,
            "智能转速",
            lay.smart_label,
            f.small,
            if smart_enabled { C_TEXT } else { C_TEXT3 },
            DT_LEFT,
        );
        text_out(
            hdc,
            "跟随温度自动调速",
            lay.smart_hint,
            f.tiny,
            C_TEXT3,
            DT_LEFT,
        );
        text_out(
            hdc,
            "编辑曲线",
            lay.edit_btn,
            f.small,
            if !control_enabled(Hit::EditCurve, &state) {
                C_TEXT3
            } else if hover == ID_EDIT_CURVE {
                C_ACCENT_HOVER
            } else {
                C_ACCENT
            },
            DT_CENTER,
        );

        let sw_labels = ["灯光", "通电自启", "开机自启"];
        let sw_hits = [Hit::Rgb, Hit::Power, Hit::Autostart];
        for (i, label) in sw_labels.iter().enumerate() {
            let enabled = control_enabled(sw_hits[i], &state);
            text_out(
                hdc,
                label,
                lay.sw_label[i],
                f.small,
                if enabled { C_TEXT } else { C_TEXT3 },
                DT_LEFT,
            );
        }

        let notice_rect = rect(
            lay.notice.left + spx(23.0, scale),
            lay.notice.top,
            (lay.notice.right - lay.notice.left) - spx(31.0, scale),
            lay.notice.bottom - lay.notice.top,
        );
        text_out(
            hdc,
            &notice_text,
            notice_rect,
            f.small,
            match notice_tone {
                NoticeTone::Error => C_RED,
                NoticeTone::Active => C_ACCENT,
                NoticeTone::Warn => C_AMBER,
                NoticeTone::Hint => C_TEXT2,
            },
            DT_LEFT,
        );

        // 底部按钮文字
        for (r, label, enabled) in [
            (&lay.reconnect, "重新连接", true),
            (
                &lay.light_btn,
                "灯光设置",
                control_enabled(Hit::LightSettings, &state),
            ),
            (&lay.exit, "退出", true),
        ] {
            text_out(
                hdc,
                label,
                *r,
                f.small,
                if enabled { C_TEXT } else { C_TEXT3 },
                DT_CENTER,
            );
        }
    }
}

/// 温度显示颜色：≥80℃ 红色。
fn temp_color(t: Option<f32>) -> u32 {
    match t {
        Some(v) if v >= 80.0 => C_RED,
        _ => C_TEXT,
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
    /// 命中测试：只有当前状态允许操作的控件才返回命中（禁用控件不显示手型、不响应点击）。
    fn hit_at(&self, x: i32, y: i32) -> Hit {
        let hit = self.lay.hit(x, y);
        if control_enabled(hit, &self.current_state()) {
            hit
        } else {
            Hit::None
        }
    }

    fn current_state(&self) -> UiState {
        match self.shared.try_lock() {
            Some(state) => state.clone(),
            None => self.state_cache.clone().unwrap_or_default(),
        }
    }

    unsafe fn on_lbutton_down(&mut self, x: i32, y: i32) {
        let hit = self.hit_at(x, y);
        self.pressed = Layout::control_id(hit);
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    unsafe fn on_mouse_move(&mut self, x: i32, y: i32) {
        // 让系统在鼠标离开窗口时发 WM_MOUSELEAVE，清掉悬停高亮；
        // 旧代码只在 WM_MOUSEMOVE 里更新 hover，鼠标移出后按钮会一直亮着。
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        let _ = TrackMouseEvent(&mut tme);

        let hit = self.hit_at(x, y);
        let id = Layout::control_id(hit);
        if id != self.hover {
            self.hover = id;
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        let cursor = match hit {
            Hit::None => IDC_ARROW,
            _ => IDC_HAND,
        };
        if let Ok(c) = LoadCursorW(None, cursor) {
            windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(c));
        }
    }

    unsafe fn on_lbutton_up(&mut self, x: i32, y: i32) {
        let pressed = self.pressed;
        self.pressed = 0;
        let hit = self.hit_at(x, y);
        let id = Layout::control_id(hit);
        if pressed == id && id != 0 {
            self.activate(hit);
        }
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    unsafe fn activate(&mut self, hit: Hit) {
        match hit {
            Hit::Gear(i) => {
                let gear = GEARS[i];
                if gear == Gear::Extreme && !self.shared.lock().turbo_allowed() {
                    self.set_error("当前供电不足，超频挡需要 9V/20V 快充");
                    return;
                }
                {
                    let mut cfg = self.cfg.lock().unwrap();
                    cfg.last_mode = Some(LastMode::Gear(gear));
                    cfg.save();
                }
                self.send(Request::SetGear(gear));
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
                // 智能模式强制「智能灯效」，超频挡强制「超频灯效」。
                {
                    let smart_enabled = self.shared.lock().smart_enabled;
                    if smart_enabled {
                        return;
                    }
                    let turbo = matches!(self.shared.lock().gear, Some(Gear::Extreme));
                    if turbo {
                        self.set_error("超频挡使用超频专用灯效，切换到其他挡位后可调灯光");
                        return;
                    }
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
                    Ok(()) => self.shared.clear_error(),
                    Err(err) => self.set_error(&err),
                }
            }
            Hit::EditCurve => {
                if self.shared.try_lock().map(|s| s.smart_enabled).unwrap_or(false) {
                    curve::open(self);
                } else {
                    self.set_error("请先开启智能转速，再编辑曲线");
                }
            }
            Hit::LightSettings => {
                let (smart, turbo) = match self.shared.try_lock() {
                    Some(s) => (s.smart_enabled, matches!(s.gear, Some(Gear::Extreme))),
                    None => (false, false),
                };
                if smart {
                    self.set_error("智能转速开启时，灯光由固件的温控灯效接管；关闭智能后可调");
                } else if turbo {
                    self.set_error("超频挡使用超频专用灯效，切换到其他挡位后可调灯光");
                } else {
                    light::open(self);
                }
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
                let (view, actual) = match app.shared.try_lock() {
                    Some(state) => (View::capture(&state), state.current_rpm),
                    None => (app.view.clone(), app.last_avg_input),
                };
                // 官方节奏：后台 `while (!Close) { LoopTask(); Thread.Sleep(500); }`，
                // 每 500ms 读一次最新实测值 push 进 10 槽滑动平均（≈5 秒窗口）。
                let now = std::time::Instant::now();
                let due = app
                    .last_avg_push
                    .map(|t| now.duration_since(t) >= std::time::Duration::from_millis(500))
                    .unwrap_or(true);
                if due && actual != 0 {
                    app.rpm_avg.push(actual);
                    app.last_avg_input = actual;
                    app.last_avg_push = Some(now);
                }
                let shown = app.rpm_avg.avg();
                let need_repaint = view != app.view || shown != app.painted_rpm;
                if need_repaint {
                    app.view = view;
                    app.painted_rpm = shown;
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
        WM_MOUSELEAVE => {
            if app.hover != 0 {
                app.hover = 0;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => DefWindowProcW(hwnd, msg, wparam, lparam),
        WM_TRAY => {
            match lparam.0 as u32 & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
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
            } else {
                // 关闭 = 收进托盘（不是最小化到任务栏）。托盘图标可能还没加成功，先补一次；
                // 即使本次仍失败也隐藏窗口，绝不留在任务栏——再次运行本程序会唤起已有实例。
                if !app.tray_added {
                    app.add_tray();
                }
                if app.tray_added {
                    app.show_main(false);
                    if !app.balloon_shown {
                        app.balloon_shown = true;
                        app.show_balloon("BS1 散热器", "已最小化到托盘，右键托盘图标可打开界面或退出");
                    }
                } else {
                    // 托盘注册失败时，至少最小化到任务栏，避免用户找不到窗口。
                    write_tray_log("close: tray 不可用，已退化为最小化到任务栏");
                    app.set_error("托盘图标不可用，已最小化到任务栏；日志：%LOCALAPPDATA%\\Bs1Ctl\\tray.log");
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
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
    // 两个二级窗口不是主窗口的子控件，必须随主窗口一起按新 DPI 重排尺寸并重绘。
    curve::resize_curve_window(app);
    curve::invalidate_curve(app.curve.hwnd);
    if app.light.visible {
        light::resize_light_window(app);
        let _ = InvalidateRect(Some(app.light.hwnd), None, false);
    }
}

// ---------------------------------------------------------------------------
// 测试辅助
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PowerMode;

    fn connected_state() -> UiState {
        UiState {
            conn: ConnKind::Ble,
            gear: Some(Gear::Quiet),
            power_mode: PowerMode::V20,
            smart_available: true,
            ..UiState::default()
        }
    }

    #[test]
    fn off_screen_window_position_is_clamped() {
        assert_eq!(clamp_axis(300, 0, 1920, 442), 300);
        assert_eq!(clamp_axis(-400, 0, 1920, 442), 0);
        assert_eq!(clamp_axis(5000, 0, 1920, 442), 1478);
        assert_eq!(clamp_axis(-2400, -1920, 3840, 442), -1920);
        assert_eq!(clamp_axis(80, 0, 300, 442), 0);
    }

    #[test]
    fn tray_start_only_stays_hidden_when_tray_exists() {
        assert!(should_show_on_start(false, false));
        assert!(should_show_on_start(false, true));
        assert!(!should_show_on_start(true, true));
        assert!(should_show_on_start(true, false));
    }

    #[test]
    fn compact_layout_keeps_every_region_on_screen() {
        let l = Layout::new(1.0);
        assert_eq!((l.client_w, l.client_h), (440, 446));
        assert!(l.info.bottom < l.ctrl.top);
        assert!(l.ctrl.bottom < l.notice.top);
        assert!(l.notice.bottom < l.reconnect.top);
        assert_eq!(l.reconnect.bottom, l.exit.bottom);
        assert_eq!(l.exit.right, 412);
        assert!(l.gauge.right <= 412 && l.target.right <= 412);
        assert!(l.gear_btns.windows(2).all(|p| p[0].right < p[1].left));
        assert!(l.cpu_value.right < l.gpu_chip.left);
    }

    #[test]
    fn switch_label_and_pill_are_both_clickable() {
        let l = Layout::new(1.0);
        for (i, hit) in [Hit::Rgb, Hit::Power, Hit::Autostart].into_iter().enumerate() {
            let label = l.sw_label[i];
            assert_eq!(l.hit((label.left + label.right) / 2, center_y(&label)), hit);
            let pill = l.sw_pill[i];
            assert_eq!(l.hit((pill.left + pill.right) / 2, center_y(&pill)), hit);
        }
    }

    #[test]
    fn device_controls_are_locked_until_connected() {
        let mut s = connected_state();
        assert!(control_enabled(Hit::Gear(0), &s));
        assert!(control_enabled(Hit::Smart, &s));
        assert!(control_enabled(Hit::Rgb, &s));
        assert!(control_enabled(Hit::LightSettings, &s));

        s.conn = ConnKind::Off;
        for hit in [
            Hit::Gear(0),
            Hit::Smart,
            Hit::Rgb,
            Hit::Power,
            Hit::LightSettings,
        ] {
            assert!(!control_enabled(hit, &s), "{hit:?} should be disabled offline");
        }
        assert!(control_enabled(Hit::Autostart, &s));
        assert!(control_enabled(Hit::Reconnect, &s));
        assert!(control_enabled(Hit::Exit, &s));
    }

    #[test]
    fn smart_mode_owns_light_but_manual_gear_remains_available() {
        let mut s = connected_state();
        s.smart_enabled = true;
        assert!(control_enabled(Hit::EditCurve, &s));
        assert!(control_enabled(Hit::Gear(1), &s));
        assert!(!control_enabled(Hit::Rgb, &s));
        assert!(!control_enabled(Hit::LightSettings, &s));
    }

    #[test]
    fn turbo_and_missing_sensors_disable_only_what_needs_them() {
        let mut s = connected_state();
        s.gear = Some(Gear::Extreme);
        s.power_mode = PowerMode::V5;
        assert!(!control_enabled(Hit::Gear(3), &s));
        assert!(control_enabled(Hit::Gear(2), &s));

        s.power_mode = PowerMode::V20;
        assert!(control_enabled(Hit::Gear(3), &s));
        assert!(!control_enabled(Hit::Rgb, &s));
        assert!(!control_enabled(Hit::LightSettings, &s));

        let mut s = connected_state();
        s.smart_available = false;
        assert!(!control_enabled(Hit::Smart, &s));
        assert_eq!(notice_for(&s).0, "未检测到温度传感器，无法启用智能转速");
        s.smart_enabled = true; // 已开启但温度不可用：仍允许关闭
        assert!(control_enabled(Hit::Smart, &s));
        assert!(control_enabled(Hit::EditCurve, &s));
    }

    #[test]
    fn notice_prefers_errors_then_explains_current_mode() {
        let mut s = connected_state();
        assert_eq!(notice_for(&s), ("关闭窗口后仍会在后台保持连接".into(), NoticeTone::Hint));

        s.last_error = "未找到 USB 连接的 Flydigi BS1（VID 04A0 / PID 2501）；未发现 Flydigi BS1".into();
        let (text, tone) = notice_for(&s);
        assert_eq!(tone, NoticeTone::Error);
        assert_eq!(text, "未发现 BS1 · 请打开散热器并退出官方客户端");
        assert!(text.chars().count() < 30);

        s.last_error.clear();
        s.smart_enabled = true;
        assert_eq!(notice_for(&s).1, NoticeTone::Active);

        s.smart_enabled = false;
        s.power_mode = PowerMode::V5;
        assert_eq!(notice_for(&s).1, NoticeTone::Warn);

        s.gear = Some(Gear::Extreme);
        s.power_mode = PowerMode::V20;
        assert!(notice_for(&s).0.contains("专用灯效"));
        assert_eq!(notice_for(&s).1, NoticeTone::Warn);

        s.conn = ConnKind::Off;
        s.gear = None;
        s.last_error.clear();
        assert!(notice_for(&s).0.contains("自动连接"));
    }

    #[test]
    fn common_long_errors_fit_the_notice_bar() {
        assert_eq!(
            friendly_error("智能控制不可用：未检测到温度传感器（ACPI 热区 / NVML）"),
            "未检测到温度传感器，无法启用智能转速"
        );
        assert_eq!(
            friendly_error("超频挡需要 9V/20V 快充供电（官方要求 18W 以上充电器）"),
            "超频挡需要 9V / 20V 快充供电"
        );
        assert_eq!(friendly_error("灯光设置失败: timeout"), "灯光设置失败: timeout");
    }
}
