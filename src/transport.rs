//! 设备传输层抽象：USB HID 与蓝牙 BLE 共用同一套协议帧。

use std::time::Duration;

use crate::protocol::Frame;
use crate::state::ConnKind;

pub enum ReadResult {
    Frame(Frame),
    /// 超时，没有数据（连接仍然正常）。
    Timeout,
    /// 链路断开 / 句柄失效。
    Closed,
}

pub trait Transport: Send {
    fn kind(&self) -> ConnKind;
    /// 给界面显示的名称，例如 "Flydigi BS1" 或 "Flydigi BS1 (00:11:22:33:44:55)"。
    fn device_label(&self) -> String;
    /// 阻塞等待一帧，最多等 `timeout`。
    fn read_frame(&mut self, timeout: Duration) -> ReadResult;
    /// 发送一帧（不含 Report ID / HID 封装，传输层内部自行封装）。
    fn write_frame(&mut self, frame: &[u8]) -> Result<(), String>;
    /// 主动关闭。
    fn close(&mut self);
}

/// 自动选择传输：优先 USB HID（插线即用、无需配对），否则蓝牙 BLE。
pub fn try_connect() -> Result<Box<dyn Transport>, String> {
    let hid_err = match crate::hid::connect() {
        Ok(t) => return Ok(t),
        Err(e) => e,
    };
    match crate::ble::connect() {
        Ok(t) => Ok(t),
        Err(ble_err) => Err(format!("{hid_err}；{ble_err}")),
    }
}
