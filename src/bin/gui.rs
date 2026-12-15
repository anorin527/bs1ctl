//! 轻量图形界面（自绘窗口 + 托盘）。
//!
//! 程序只做一件事：管理 Flydigi BS1 散热器。界面由 Win32 + GDI/GDI+ 自绘，
//! 不依赖任何第三方 UI 框架，发布体积与启动速度接近原生。
//!
//! 单实例：重复启动时不会开第二个进程，而是把已在运行的窗口显示到前台；
//! 开机自启（`--tray`）遇到已有实例则直接静默退出。

#![windows_subsystem = "windows"]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_SHOW};

use bs1ctl_core::config::AppConfig;
use bs1ctl_core::ui;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把已在运行的窗口叫到前台（`--tray` 启动时不打扰用户）。
unsafe fn activate_existing(start_hidden: bool) {
    let class = wide(ui::WINDOW_CLASS);
    for _ in 0..20 {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class.as_ptr()), None) {
            if !hwnd.is_invalid() {
                if !start_hidden {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn main() {
    // 正常情况下内嵌清单已设置 Per-Monitor V2；这里是没有 windres 时漏嵌清单的兜底。
    // 清单先到时该调用会返回失败（已设置），忽略即可。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let start_hidden = std::env::args().any(|arg| arg == "--tray");

    // SAFETY: 只创建命名互斥量；句柄活到进程结束即可，无需显式关闭。
    let _mutex: Option<HANDLE> = unsafe {
        let name = wide("Local\\Bs1CtlGuiSingleton");
        let handle = CreateMutexW(None, true, PCWSTR(name.as_ptr())).ok();
        if GetLastError() == ERROR_ALREADY_EXISTS {
            activate_existing(start_hidden);
            std::process::exit(0);
        }
        handle
    };

    let cfg = Arc::new(Mutex::new(AppConfig::load()));
    std::process::exit(ui::run(cfg, start_hidden));
}
