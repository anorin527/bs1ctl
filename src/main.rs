//! Flydigi BS1 散热器极简控制程序 —— 托盘小窗 GUI。
//!
//! 官方 FlydigiSpaceStation 客户端约 300MB（WPF + 游戏手柄/屏幕/广告/更新器），
//! 本程序只保留 BS1 散热器控制：连接（USB HID / 蓝牙 BLE）、四挡固定转速、
//! 实时转速、灯光开关、通电自启、开机自启。无网络、无遥测、无广告。

#![windows_subsystem = "windows"]

mod ble;
mod config;
mod device;
mod gui;
mod hid;
mod protocol;
mod state;
mod transport;

use std::sync::{Arc, Mutex};

/// GUI 子系统程序没有控制台，panic 默认不落地；把崩溃信息写到临时文件便于排查。
fn install_panic_logger() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "非字符串 panic".to_string()
        };
        let backtrace = std::backtrace::Backtrace::force_capture();
        let text = format!(
            "目标线程: {name}\n位置: {location}\n消息: {payload}\n\n{backtrace}\n"
        );
        let path = std::env::temp_dir().join("bs1ctl-panic.log");
        let _ = std::fs::write(&path, text);
    }));
}

fn main() {
    install_panic_logger();
    let args: Vec<String> = std::env::args().collect();
    let probe = args.iter().any(|a| a == "--probe");
    let selftest = args.iter().any(|a| a == "--selftest");
    if probe || selftest {
        // 命令行诊断：结果写到 %TEMP%\bs1ctl-probe.log（GUI 子系统无控制台）。
        let code = device::probe(selftest);
        std::process::exit(code);
    }
    let cfg = Arc::new(Mutex::new(config::AppConfig::load()));
    let shared = state::Shared::new();
    let code = gui::run(shared, cfg);
    std::process::exit(code);
}
