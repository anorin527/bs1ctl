//! 界面线程与设备工作线程之间共享的状态。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::protocol::{Gear, SmartStartStop};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnKind {
    Off,
    Connecting,
    Hid,
    Ble,
}

impl ConnKind {
    pub fn label_zh(self) -> &'static str {
        match self {
            ConnKind::Off => "未连接",
            ConnKind::Connecting => "正在连接…",
            ConnKind::Hid => "已连接（USB）",
            ConnKind::Ble => "已连接（蓝牙）",
        }
    }
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub conn: ConnKind,
    pub device: String,
    pub firmware: String,
    pub current_rpm: u16,
    pub target_rpm: u16,
    pub realtime: bool,
    pub gear: Option<Gear>,
    pub smart_start_stop: SmartStartStop,
    pub rgb_on: bool,
    pub power_on_start: bool,
    /// 设备侧四个固定挡位槽的 RPM（0x27 查询结果），用于界面显示。
    pub gear_table: [u16; 4],
    /// 最近一次错误（连接失败、写入失败等），为空表示无错误。
    pub last_error: String,
    /// 状态帧计数，GUI 可据此判断是否收到过设备数据。
    pub frames_received: u64,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            conn: ConnKind::Off,
            device: String::new(),
            firmware: String::new(),
            current_rpm: 0,
            target_rpm: 0,
            realtime: false,
            gear: None,
            smart_start_stop: SmartStartStop::Unknown,
            rgb_on: false,
            power_on_start: false,
            gear_table: [0; 4],
            last_error: String::new(),
            frames_received: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    SetGear(Gear),
    SetRealtimeRpm(u16),
    SetRgb(bool),
    SetPowerOnStart(bool),
    /// 断开并重新连接。
    Reconnect,
    Shutdown,
}

pub struct Shared {
    pub state: Mutex<UiState>,
    shutting_down: AtomicBool,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(UiState::default()),
            shutting_down: AtomicBool::new(false),
        })
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, UiState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_conn(&self, kind: ConnKind) {
        self.lock().conn = kind;
    }

    pub fn set_error(&self, error: impl Into<String>) {
        let mut st = self.lock();
        st.last_error = error.into();
    }

    pub fn clear_error(&self) {
        self.lock().last_error.clear();
    }

    pub fn request_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}
