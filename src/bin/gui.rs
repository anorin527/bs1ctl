//! 轻量图形界面（自绘窗口 + 托盘）。
//!
//! 程序只做一件事：管理 Flydigi BS1 散热器。界面由 Win32 + GDI/GDI+ 自绘，
//! 不依赖任何第三方 UI 框架，发布体积与启动速度接近原生。

#![windows_subsystem = "windows"]

use std::sync::{Arc, Mutex};

use bs1ctl_core::config::AppConfig;
use bs1ctl_core::ui;

fn main() {
    let cfg = Arc::new(Mutex::new(AppConfig::load()));
    let start_hidden = std::env::args().any(|arg| arg == "--tray");
    std::process::exit(ui::run(cfg, start_hidden));
}
