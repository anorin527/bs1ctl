//! bs1ctl 核心库：协议、传输（HID/BLE）、设备线程、温度采样与智能调速。
//!
//! - `bs1ctl-gui`：自绘深色界面的窗口/托盘程序；
//! - `bs1ctl`：命令行诊断/验证工具。

pub mod autostart;
pub mod avg;
pub mod ble;
pub mod config;
pub mod device;
pub mod hid;
pub mod protocol;
pub mod rgb;
pub mod rpm_test;
pub mod sensors;
pub mod smart;
pub mod state;
pub mod transport;
pub mod ui;
