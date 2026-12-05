//! 界面线程与设备工作线程之间共享的状态。
//!
//! v0.2 起界面是本仓库自绘的 Rust 窗口（界面线程轮询 `Shared`），核心不再主动回调，
//! 只把状态写进 `Shared`；命令通过 `Request` 通道下发。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::protocol::{Gear, PowerMode, SmartStartStop};
use crate::rgb::LightSettings;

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
    /// 状态帧计数，界面可据此判断是否收到过设备数据。
    pub frames_received: u64,
    /// 温度读数（摄氏度）；None = 该来源不可用。
    pub cpu_temp_c: Option<f32>,
    pub gpu_temp_c: Option<f32>,
    /// 智能转速是否开启。
    pub smart_enabled: bool,
    /// 智能控制最近一次下发的目标转速。
    pub smart_target_rpm: u16,
    /// 供电模式（5V / 9V / 20V），来自 0xEF 状态帧。
    pub power_mode: PowerMode,
    /// 温度传感器是否有可用来源。
    pub smart_available: bool,
    /// 当前灯效设置（非智能模式）。
    pub light: LightSettings,
}

impl UiState {
    /// 当前供电下可用的最高转速。
    pub fn power_max_rpm(&self) -> u16 {
        self.power_mode.max_rpm()
    }

    /// 当前供电是否允许超频挡。
    pub fn turbo_allowed(&self) -> bool {
        self.power_mode.turbo_allowed()
    }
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
            cpu_temp_c: None,
            gpu_temp_c: None,
            smart_enabled: false,
            smart_target_rpm: 0,
            power_mode: PowerMode::Unknown,
            smart_available: false,
            light: LightSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    SetGear(Gear),
    SetRealtimeRpm(u16),
    SetRgb(bool),
    SetPowerOnStart(bool),
    SetSmart(bool),
    /// 设置自定义灯效（模式 + 颜色 + 亮度）。
    SetLight(LightSettings),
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

    /// 非阻塞加锁：UI 线程用它避免被工作线程的短持有阻塞。
    pub fn try_lock(&self) -> Option<std::sync::MutexGuard<'_, UiState>> {
        self.state.try_lock().ok()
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
