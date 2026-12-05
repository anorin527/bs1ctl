//! 托盘小窗 GUI：纯 Win32（windows crate），无第三方 UI 依赖。
//!
//! 设计目标：一个 300KB 级的 exe，替代官方 300MB 客户端里"散热器控制"那一小块：
//! 连接状态 / 当前转速 / 四挡固定挡位 / 实时转速滑杆 / 灯光开关 / 通电自启 / 开机自启。

use std::cell::Cell;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, UpdateWindow, CLIP_DEFAULT_PRECIS,
    CLEARTYPE_QUALITY, COLOR_WINDOW, DEFAULT_CHARSET, DEFAULT_GUI_FONT, DEFAULT_PITCH, HBRUSH,
    HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    TBS_AUTOTICKS, TBS_HORZ, TBM_SETPAGESIZE, TBM_SETPOS, TBM_SETRANGE, TBM_SETTICFREQ,
    TB_ENDTRACK, TB_LINEDOWN, TB_LINEUP, TB_PAGEDOWN, TB_PAGEUP, TB_THUMBPOSITION,
    TB_THUMBTRACK,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, GetDpiForSystem};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{AppConfig, LastMode};
use crate::protocol::Gear;
use crate::state::{ConnKind, Request, Shared};

const APP_NAME: &str = "BS1 散热器控制";
const CLASS_NAME: &str = "Bs1CtlMainWnd";
const WM_APP_NOTIFY: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 400;
const TRAY_ID: u32 = 1;

// 控件 ID
const ID_STATUS: i32 = 101;
const ID_RPM: i32 = 102;
const ID_MODE: i32 = 103;
const ID_GEAR_LABEL: i32 = 104;
const ID_RPM_LABEL: i32 = 105;
const ID_RPM_VALUE: i32 = 106;
const ID_GEAR_BASE: i32 = 201;
const ID_SLIDER: i32 = 301;
const ID_RGB: i32 = 401;
const ID_POWER_ON_START: i32 = 402;
const ID_AUTOSTART: i32 = 403;
const ID_RECONNECT: i32 = 501;
const ID_EXIT: i32 = 502;
const ID_TRAY_SHOW: i32 = 9001;
const ID_TRAY_EXIT: i32 = 9002;

const SLIDER_MIN: u16 = 500;
const SLIDER_MAX: u16 = 4000;
const SLIDER_THROTTLE: Duration = Duration::from_millis(150);
/// windows crate 0.62 未生成 TBM_GETPOS 常量（commctrl.h 里是 0x0400），本地补上。
const TBM_GETPOS_MSG: u32 = 0x0400;

// 控件样式（winuser.h / commctrl.h 数值）
const WS_CHILD_VIS: u32 = 0x4000_0000 | 0x1000_0000; // WS_CHILD | WS_VISIBLE
const WS_TAB: u32 = 0x0001_0000; // WS_TABSTOP
const BS_AUTOCHECKBOX_V: u32 = 0x0000_0003;
const BS_PUSHBUTTON_V: u32 = 0x0000_0000;
const TBS_STYLE_V: u32 = TBS_HORZ | TBS_AUTOTICKS;

const AUTOSTART_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const AUTOSTART_VALUE: &str = "Bs1Ctl";

thread_local! {
    static CTX: Cell<*mut AppCtx> = const { Cell::new(std::ptr::null_mut()) };
}

fn with_ctx<R>(f: impl FnOnce(&mut AppCtx) -> R) -> Option<R> {
    CTX.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: 指针由 run() 中的 Box<AppCtx> 持有，生命周期覆盖整个消息循环；
            // WndProc 与 run() 在同一个 UI 线程上执行。
            Some(unsafe { f(&mut *ptr) })
        }
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pcw(v: &[u16]) -> PCWSTR {
    PCWSTR(v.as_ptr())
}

fn null_pcwstr() -> PCWSTR {
    PCWSTR(std::ptr::null())
}

/// 弹出托盘菜单（右键）。
unsafe fn popup_tray_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else { return };
    let show = wide("显示 / 隐藏");
    let exit = wide("退出");
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_SHOW as usize, pcw(&show));
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_EXIT as usize, pcw(&exit));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        None,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
}

fn exe_path() -> String {
    let mut buf = vec![0u16; 1024];
    // SAFETY: 提供有效可写缓冲，API 只写入该缓冲。
    let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if n == 0 || n >= buf.len() {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n])
}

fn autostart_enabled() -> bool {
    // SAFETY: 读取 HKCU 下的 Run 项；句柄按需释放。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(AUTOSTART_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key).0
            != ERROR_SUCCESS.0
        {
            return false;
        }
        let val = wide(AUTOSTART_VALUE);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len: u32 = 0;
        let rc = RegQueryValueExW(key, pcw(&val), None, Some(&mut ty), None, Some(&mut len));
        let _ = RegCloseKey(key);
        rc.0 == ERROR_SUCCESS.0 && len > 0
    }
}

fn set_autostart(enabled: bool) -> Result<(), String> {
    // SAFETY: 写 HKCU 下的 Run 项；路径来自当前 exe。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(AUTOSTART_KEY);
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key);
        if rc.0 != ERROR_SUCCESS.0 {
            return Err(format!("打开注册表失败（错误码 {}）", rc.0));
        }
        let result = if enabled {
            let exe = exe_path();
            if exe.is_empty() {
                Err("获取程序路径失败".to_string())
            } else {
                let cmd = format!("\"{exe}\" --tray");
                let mut data = wide(&cmd);
                // 去掉末尾 NUL 再按字节写入（注册表写 REG_SZ 通常不含 NUL）。
                data.pop();
                let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
                let val = wide(AUTOSTART_VALUE);
                let rc = RegSetValueExW(key, pcw(&val), None, REG_SZ, Some(bytes));
                if rc.0 == ERROR_SUCCESS.0 {
                    Ok(())
                } else {
                    Err(format!("写入注册表失败（错误码 {}）", rc.0))
                }
            }
        } else {
            let val = wide(AUTOSTART_VALUE);
            let rc = RegDeleteValueW(key, pcw(&val));
            if rc.0 == ERROR_SUCCESS.0 || rc.0 == 2 {
                // 2 = ERROR_FILE_NOT_FOUND，本来就没设置
                Ok(())
            } else {
                Err(format!("删除注册表值失败（错误码 {}）", rc.0))
            }
        };
        let _ = RegCloseKey(key);
        result
    }
}

struct AppCtx {
    shared: Arc<Shared>,
    cfg: Arc<Mutex<AppConfig>>,
    requests: Option<Sender<Request>>,
    worker_join: Option<JoinHandle<()>>,
    hwnd: HWND,
    hinstance: HINSTANCE,
    dpi: u32,
    font: HFONT,
    h_status: HWND,
    h_rpm: HWND,
    h_mode: HWND,
    h_gear: [HWND; 4],
    h_slider: HWND,
    h_rpm_value: HWND,
    h_rgb: HWND,
    h_power_on_start: HWND,
    h_autostart: HWND,
    h_reconnect: HWND,
    h_exit: HWND,
    tray_added: bool,
    hicon: HICON,
    taskbar_created_msg: u32,
    slider_dragging: bool,
    last_slider_send: Instant,
    last_slider_pos: u16,
    autostart_on: bool,
    last_tip: String,
    exiting: bool,
}

impl AppCtx {
    fn s(&self, v: i32) -> i32 {
        (v * self.dpi as i32 + 48) / 96
    }

    fn send(&self, req: Request) {
        if let Some(tx) = self.requests.as_ref() {
            let _ = tx.send(req);
        }
    }

    fn save_cfg(&self) {
        if let Ok(cfg) = self.cfg.lock() {
            cfg.save();
        }
    }

    fn set_last_mode(&self, mode: LastMode) {
        if let Ok(mut cfg) = self.cfg.lock() {
            cfg.last_mode = Some(mode);
            cfg.save();
        }
    }

    unsafe fn set_text(&self, hwnd: HWND, text: &str) {
        let w = wide(text);
        let _ = SetWindowTextW(hwnd, pcw(&w));
    }

    unsafe fn create_child(
        &self,
        class: &[u16],
        text: &[u16],
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
    ) -> HWND {
        let ctrl = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcw(class),
            pcw(text),
            WINDOW_STYLE(style | WS_CHILD_VIS),
            self.s(x),
            self.s(y),
            self.s(w),
            self.s(h),
            Some(self.hwnd),
            Some(HMENU(id as isize as *mut core::ffi::c_void)),
            Some(self.hinstance),
            None,
        )
        .unwrap_or_default();
        if !ctrl.0.is_null() && !self.font.0.is_null() {
            SendMessageW(
                ctrl,
                WM_SETFONT,
                Some(WPARAM(self.font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
        ctrl
    }

    fn create_controls(&mut self) {
        let (static_cls, button_cls, trackbar_cls) = (wide("STATIC"), wide("BUTTON"), wide("msctls_trackbar32"));
        let (status, rpm, mode) = (wide("状态：启动中…"), wide("转速：--"), wide("模式：--"));
        let (gear_label, rpm_label, rpm_value) =
            (wide("固定挡位"), wide("手动转速（实时模式）"), wide("-- RPM"));
        let (btn_quiet, btn_std, btn_perf, btn_turbo) =
            (wide("静音"), wide("标准"), wide("强劲"), wide("超频"));
        let (rgb, power_on, autostart) = (wide("灯光"), wide("通电自启"), wide("开机自启"));
        let (reconnect, exit) = (wide("重新连接"), wide("退出"));
        // 空标题必须是合法的 NUL 结尾缓冲；&[] 的 as_ptr() 是悬垂对齐地址，传给
        // CreateWindowExW 会让 USER32 访问非法内存（本程序曾因此崩溃）。
        let empty_title = wide("");

        // SAFETY: 本函数只在 UI 线程、窗口创建后调用；所有文本缓冲在调用期间有效。
        unsafe {
            self.h_status = self.create_child(&static_cls, &status, 0, 16, 12, 348, 20, ID_STATUS);
            self.h_rpm = self.create_child(&static_cls, &rpm, 0, 16, 36, 348, 20, ID_RPM);
            self.h_mode = self.create_child(&static_cls, &mode, 0, 16, 60, 348, 20, ID_MODE);
            self.create_child(&static_cls, &gear_label, 0, 16, 92, 200, 18, ID_GEAR_LABEL);
            self.h_gear = [
                self.create_child(&button_cls, &btn_quiet, WS_TAB | BS_PUSHBUTTON_V, 16, 112, 80, 28, ID_GEAR_BASE),
                self.create_child(&button_cls, &btn_std, WS_TAB | BS_PUSHBUTTON_V, 104, 112, 80, 28, ID_GEAR_BASE + 1),
                self.create_child(&button_cls, &btn_perf, WS_TAB | BS_PUSHBUTTON_V, 192, 112, 80, 28, ID_GEAR_BASE + 2),
                self.create_child(&button_cls, &btn_turbo, WS_TAB | BS_PUSHBUTTON_V, 280, 112, 80, 28, ID_GEAR_BASE + 3),
            ];
            self.create_child(&static_cls, &rpm_label, 0, 16, 150, 280, 18, ID_RPM_LABEL);
            self.h_slider = self.create_child(
                &trackbar_cls,
                &empty_title,
                WS_TAB | TBS_STYLE_V,
                16, 168, 210, 30, ID_SLIDER,
            );
            self.h_rpm_value = self.create_child(&static_cls, &rpm_value, 0, 236, 174, 120, 20, ID_RPM_VALUE);
            self.h_rgb = self.create_child(&button_cls, &rgb, WS_TAB | BS_AUTOCHECKBOX_V, 16, 206, 90, 22, ID_RGB);
            self.h_power_on_start = self.create_child(
                &button_cls,
                &power_on,
                WS_TAB | BS_AUTOCHECKBOX_V,
                120, 206, 110, 22, ID_POWER_ON_START,
            );
            self.h_autostart = self.create_child(
                &button_cls,
                &autostart,
                WS_TAB | BS_AUTOCHECKBOX_V,
                16, 232, 120, 22, ID_AUTOSTART,
            );
            self.h_reconnect = self.create_child(&button_cls, &reconnect, WS_TAB | BS_PUSHBUTTON_V, 16, 268, 100, 30, ID_RECONNECT);
            self.h_exit = self.create_child(&button_cls, &exit, WS_TAB | BS_PUSHBUTTON_V, 128, 268, 80, 30, ID_EXIT);

            // 滑杆范围与初始值
            SendMessageW(
                self.h_slider,
                TBM_SETRANGE,
                Some(WPARAM(1)),
                Some(LPARAM((((SLIDER_MAX as isize) << 16) | SLIDER_MIN as isize) as isize)),
            );
            SendMessageW(self.h_slider, TBM_SETTICFREQ, Some(WPARAM(500)), None);
            SendMessageW(self.h_slider, TBM_SETPAGESIZE, Some(WPARAM(100)), None);
            let initial = self
                .cfg
                .lock()
                .ok()
                .and_then(|c| c.last_mode)
                .map(|m| match m {
                    LastMode::Gear(g) => match g {
                        Gear::Quiet => 1700,
                        Gear::Standard => 2400,
                        Gear::Performance => 3000,
                        Gear::Extreme => 3500,
                    },
                    LastMode::Realtime(rpm) => rpm,
                })
                .unwrap_or(1700)
                .clamp(SLIDER_MIN, SLIDER_MAX);
            SendMessageW(self.h_slider, TBM_SETPOS, Some(WPARAM(1)), Some(LPARAM(initial as isize)));
            self.last_slider_pos = initial;
        }
    }

    fn add_tray(&mut self) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.hicon,
            ..Default::default()
        };
        let tip = format!("{APP_NAME} · 未连接");
        for (i, u) in tip.encode_utf16().take(127).enumerate() {
            nid.szTip[i] = u;
        }
        // SAFETY: nid 为有效结构，仅在调用期间使用。
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        self.tray_added = ok;
    }

    fn remove_tray(&mut self) {
        if !self.tray_added {
            return;
        }
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        };
        // SAFETY: 同上。
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.tray_added = false;
    }

    fn update_tray_tip(&mut self, text: &str) {
        if !self.tray_added || self.last_tip == text {
            return;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_TIP,
            ..Default::default()
        };
        for (i, u) in text.encode_utf16().take(127).enumerate() {
            nid.szTip[i] = u;
        }
        // SAFETY: 同上。
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        self.last_tip = text.to_string();
    }

    fn toggle_window(&mut self) {
        // SAFETY: 标准 Win32 调用。
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                if let Ok(mut cfg) = self.cfg.lock() {
                    cfg.win_visible = false;
                }
                self.save_cfg();
            } else {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
                let _ = SetForegroundWindow(self.hwnd);
                if let Ok(mut cfg) = self.cfg.lock() {
                    cfg.win_visible = true;
                }
                self.save_cfg();
            }
        }
    }

    fn refresh_ui(&mut self) {
        let (conn, device, firmware, current, target, realtime, gear, rgb_on, power_on_start, last_error) = {
            let st = self.shared.lock();
            (
                st.conn,
                st.device.clone(),
                st.firmware.clone(),
                st.current_rpm,
                st.target_rpm,
                st.realtime,
                st.gear,
                st.rgb_on,
                st.power_on_start,
                st.last_error.clone(),
            )
        };

        let status_text = if !last_error.is_empty() {
            format!("状态：{}{}", conn.label_zh(), format!("（{last_error}）"))
        } else if device.is_empty() {
            format!("状态：{}", conn.label_zh())
        } else {
            format!("状态：{}  {device}", conn.label_zh())
        };
        let rpm_text = if conn == ConnKind::Off {
            "转速：--".to_string()
        } else {
            format!("转速：{current} RPM    目标：{target} RPM")
        };
        let mut mode_text = if realtime {
            "模式：实时转速".to_string()
        } else if let Some(g) = gear {
            format!("模式：固定挡位 · {}", g.name_zh())
        } else {
            "模式：--".to_string()
        };
        if !firmware.is_empty() {
            mode_text.push_str(&format!("    固件 {firmware}"));
        }

        // SAFETY: 文本缓冲在调用期间有效。
        unsafe {
            self.set_text(self.h_status, &status_text);
            self.set_text(self.h_rpm, &rpm_text);
            self.set_text(self.h_mode, &mode_text);
            self.set_text(self.h_rpm_value, &format!("{target} RPM"));
            if !self.slider_dragging {
                SendMessageW(
                    self.h_slider,
                    TBM_SETPOS,
                    Some(WPARAM(1)),
                    Some(LPARAM(target.clamp(SLIDER_MIN, SLIDER_MAX) as isize)),
                );
            }
            SendMessageW(
                self.h_rgb,
                BM_SETCHECK,
                Some(WPARAM(if rgb_on { 1 } else { 0 })),
                None,
            );
            let power_on = self
                .cfg
                .lock()
                .map(|c| c.power_on_start)
                .unwrap_or(power_on_start);
            SendMessageW(
                self.h_power_on_start,
                BM_SETCHECK,
                Some(WPARAM(if power_on { 1 } else { 0 })),
                None,
            );
            SendMessageW(
                self.h_autostart,
                BM_SETCHECK,
                Some(WPARAM(if self.autostart_on { 1 } else { 0 })),
                None,
            );
        }

        let tip = if last_error.is_empty() {
            format!("{APP_NAME} · {}{}", conn.label_zh(), if current > 0 { format!(" · {current} RPM") } else { String::new() })
        } else {
            format!("{APP_NAME} · {}", conn.label_zh())
        };
        self.update_tray_tip(&tip);
    }

    fn click_gear(&mut self, gear: Gear) {
        self.set_last_mode(LastMode::Gear(gear));
        self.send(Request::SetGear(gear));
        self.refresh_ui();
    }

    fn apply_slider(&mut self, rpm: u16, throttle: bool) {
        if throttle && self.last_slider_send.elapsed() < SLIDER_THROTTLE {
            return;
        }
        self.last_slider_send = Instant::now();
        self.last_slider_pos = rpm;
        self.set_last_mode(LastMode::Realtime(rpm));
        self.send(Request::SetRealtimeRpm(rpm));
        // SAFETY: 更新数值标签。
        unsafe {
            self.set_text(self.h_rpm_value, &format!("{rpm} RPM"));
        }
    }

    fn slider_pos(&self) -> u16 {
        // SAFETY: 读取滑杆位置。
        let pos = unsafe { SendMessageW(self.h_slider, TBM_GETPOS_MSG, None, None) };
        (pos.0 as i64).clamp(SLIDER_MIN as i64, SLIDER_MAX as i64) as u16
    }

    fn toggle_autostart(&mut self) {
        let want = !self.autostart_on;
        match set_autostart(want) {
            Ok(()) => {
                self.autostart_on = want;
                // SAFETY: 刷新复选框。
                unsafe {
                    SendMessageW(
                        self.h_autostart,
                        BM_SETCHECK,
                        Some(WPARAM(if want { 1 } else { 0 })),
                        None,
                    );
                }
            }
            Err(e) => {
                // SAFETY: 用状态栏提示错误。
                unsafe {
                    self.set_text(self.h_status, &format!("状态：设置开机自启失败（{e}）"));
                }
            }
        }
    }

    fn save_geometry(&self) {
        // SAFETY: 读取窗口位置。
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
            if let Ok(mut cfg) = self.cfg.lock() {
                cfg.win_x = rc.left;
                cfg.win_y = rc.top;
                cfg.save();
            }
        }
    }

    fn handle(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_APP_NOTIFY => {
                self.refresh_ui();
                LRESULT(0)
            }
            WM_APP_TRAY => {
                match lparam.0 as u32 {
                    WM_LBUTTONUP => self.toggle_window(),
                    WM_RBUTTONUP => {
                        // SAFETY: 标准托盘菜单。
                        unsafe { popup_tray_menu(hwnd) };
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_ID => {
                self.refresh_ui();
                LRESULT(0)
            }
            WM_HSCROLL => {
                if lparam.0 == self.h_slider.0 as isize {
                    let code = (wparam.0 & 0xFFFF) as u32;
                    match code {
                        TB_THUMBTRACK | TB_THUMBPOSITION => {
                            self.slider_dragging = true;
                            let pos = self.slider_pos();
                            self.apply_slider(pos, true);
                        }
                        TB_ENDTRACK => {
                            self.slider_dragging = false;
                            let pos = self.slider_pos();
                            self.apply_slider(pos, false);
                        }
                        TB_LINEUP | TB_LINEDOWN | TB_PAGEUP | TB_PAGEDOWN => {
                            let pos = self.slider_pos();
                            self.apply_slider(pos, false);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if code == BN_CLICKED || code == 0 {
                    match id {
                        ID_GEAR_BASE => self.click_gear(Gear::Quiet),
                        x if x == ID_GEAR_BASE + 1 => self.click_gear(Gear::Standard),
                        x if x == ID_GEAR_BASE + 2 => self.click_gear(Gear::Performance),
                        x if x == ID_GEAR_BASE + 3 => self.click_gear(Gear::Extreme),
                        ID_RGB => {
                            // SAFETY: 读取复选框状态。
                            let checked = unsafe { SendMessageW(self.h_rgb, BM_GETCHECK, None, None) }.0 != 0;
                            self.send(Request::SetRgb(checked));
                        }
                        ID_POWER_ON_START => {
                            // SAFETY: 读取复选框状态。
                            let checked = unsafe { SendMessageW(self.h_power_on_start, BM_GETCHECK, None, None) }.0 != 0;
                            self.send(Request::SetPowerOnStart(checked));
                            if let Ok(mut cfg) = self.cfg.lock() {
                                cfg.power_on_start = checked;
                                cfg.save();
                            }
                        }
                        ID_AUTOSTART => self.toggle_autostart(),
                        ID_RECONNECT => {
                            self.send(Request::Reconnect);
                        }
                        ID_EXIT | ID_TRAY_EXIT => self.exit_app(),
                        ID_TRAY_SHOW => self.toggle_window(),
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                // 关闭按钮 → 收进托盘，不退出。
                if let Ok(mut cfg) = self.cfg.lock() {
                    cfg.win_visible = false;
                    cfg.save();
                }
                // SAFETY: 隐藏窗口。
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                self.save_geometry();
                self.remove_tray();
                // SAFETY: 结束消息循环。
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            msg if msg == self.taskbar_created_msg && self.taskbar_created_msg != 0 => {
                // 资源管理器重启后重新添加托盘图标。
                self.tray_added = false;
                self.add_tray();
                LRESULT(0)
            }
            _ => {
                // SAFETY: 默认消息处理。
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    fn exit_app(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        if let Some(tx) = self.requests.as_ref() {
            let _ = tx.send(Request::Shutdown);
        }
        self.shared.request_shutdown();
        self.remove_tray();
        // SAFETY: 销毁窗口 → 触发 WM_DESTROY → PostQuitMessage。
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.requests.as_ref() {
            let _ = tx.send(Request::Shutdown);
        }
        self.shared.request_shutdown();
        if let Some(j) = self.worker_join.take() {
            let _ = j.join();
        }
        self.remove_tray();
        if !self.font.0.is_null() {
            // SAFETY: 释放 GDI 字体句柄。
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            self.font = HFONT(std::ptr::null_mut());
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(res) = with_ctx(|ctx| ctx.handle(hwnd, msg, wparam, lparam)) {
        res
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn create_ui_font(dpi: u32, weight: i32) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    let height = -((9 * dpi as i32) / 72);
    // SAFETY: 创建 GDI 字体；失败时退回系统 GUI 字体。
    unsafe {
        let font = CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            pcw(&face),
        );
        if font.0.is_null() {
            HFONT(GetStockObject(DEFAULT_GUI_FONT).0)
        } else {
            font
        }
    }
}

/// 创建主窗口并运行消息循环，返回进程退出码。
pub fn run(shared: Arc<Shared>, cfg: Arc<Mutex<AppConfig>>) -> i32 {
    // SAFETY: GUI 线程初始化 + 窗口创建，标准 Win32 用法。
    unsafe {
        let _ = SetProcessDPIAware();
        let hinstance = match GetModuleHandleW(null_pcwstr()) {
            Ok(module) => HINSTANCE(module.0),
            Err(_) => return 1,
        };
        let hicon = LoadIconW(None, IDI_APPLICATION).unwrap_or_else(|_| HICON(std::ptr::null_mut()));
        let hcursor = LoadCursorW(None, IDC_ARROW).unwrap_or_else(|_| HCURSOR(std::ptr::null_mut()));

        let class_wide = wide(CLASS_NAME);
        let title_wide = wide(APP_NAME);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: hicon,
            hCursor: hcursor,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut core::ffi::c_void),
            lpszMenuName: null_pcwstr(),
            lpszClassName: pcw(&class_wide),
        };
        if RegisterClassW(&wc) == 0 {
            return 1;
        }

        // 计算带边框的窗口尺寸（客户区 380 x 320）。
        let dpi = GetDpiForSystem().max(96);
        let scale = |v: i32| (v * dpi as i32 + 48) / 96;
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: scale(380),
            bottom: scale(320),
        };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE(0), dpi);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        let (mut x, mut y) = (CW_USEDEFAULT, CW_USEDEFAULT);
        let (mut start_visible, mut cfg_power_on) = (true, false);
        if let Ok(c) = cfg.lock() {
            if c.win_x != i32::MIN && c.win_y != i32::MIN {
                x = c.win_x;
                y = c.win_y;
            }
            start_visible = c.win_visible;
            cfg_power_on = c.power_on_start;
        }
        if std::env::args().any(|a| a == "--tray") {
            start_visible = false;
        }

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcw(&class_wide),
            pcw(&title_wide),
            style,
            x,
            y,
            win_w,
            win_h,
            None,
            None,
            Some(hinstance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return 1,
        };
        let dpi = GetDpiForWindow(hwnd).max(96);

        // 通用控件（滑杆需要 ICC_BAR_CLASSES）。
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let taskbar_created_msg = {
            let name = wide("TaskbarCreated");
            RegisterWindowMessageW(pcw(&name))
        };

        let mut ctx = Box::new(AppCtx {
            shared: shared.clone(),
            cfg: cfg.clone(),
            requests: None,
            worker_join: None,
            hwnd,
            hinstance,
            dpi,
            font: HFONT(std::ptr::null_mut()),
            h_status: HWND::default(),
            h_rpm: HWND::default(),
            h_mode: HWND::default(),
            h_gear: [HWND::default(); 4],
            h_slider: HWND::default(),
            h_rpm_value: HWND::default(),
            h_rgb: HWND::default(),
            h_power_on_start: HWND::default(),
            h_autostart: HWND::default(),
            h_reconnect: HWND::default(),
            h_exit: HWND::default(),
            tray_added: false,
            hicon,
            taskbar_created_msg,
            slider_dragging: false,
            last_slider_send: Instant::now() - SLIDER_THROTTLE,
            last_slider_pos: 1700,
            autostart_on: autostart_enabled(),
            last_tip: String::new(),
            exiting: false,
        });
        ctx.font = create_ui_font(dpi, 400);
        ctx.create_controls();
        if cfg_power_on {
            SendMessageW(
                ctx.h_power_on_start,
                BM_SETCHECK,
                Some(WPARAM(1)),
                None,
            );
        }
        ctx.add_tray();

        // 启动设备工作线程；状态变化时通过 PostMessage 唤醒 UI。
        let hwnd_raw = hwnd.0 as isize;
        let notify: Box<dyn Fn() + Send> = Box::new(move || {
            // 句柄可能已失效，PostMessageW 会安全失败。
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                WM_APP_NOTIFY,
                WPARAM(0),
                LPARAM(0),
            );
        });
        let worker = crate::device::spawn(shared.clone(), cfg.clone(), notify);
        ctx.requests = Some(worker.requests);
        ctx.worker_join = Some(worker.join);

        let ctx_ptr: *mut AppCtx = &mut *ctx;
        CTX.with(|cell| cell.set(ctx_ptr));

        if start_visible {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }
        let _ = SetTimer(Some(hwnd), TIMER_ID, TIMER_MS, None);
        ctx.refresh_ui();

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_ID);
        CTX.with(|cell| cell.set(std::ptr::null_mut()));
        // SAFETY: ctx 由 Box 独占，消息循环结束后恢复所有权。
        let mut ctx = Box::from_raw(ctx_ptr);
        ctx.shutdown();
        let _ = UnregisterClassW(pcw(&class_wide), Some(hinstance));
        drop(ctx);
        msg.wParam.0 as i32
    }
}
