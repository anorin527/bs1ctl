//! 蓝牙低功耗（BLE）传输层：通过 WinRT 连接 Flydigi BS1 散热器。
//!
//! # 为什么用 WinRT，而不是 Win32 `bluetoothleapis.h`
//!
//! 传统 Win32 GATT API（`BluetoothGATTGetServices` 等）需要一个
//! `BLUETOOTH_GATT_DEVICE_HANDLE`，而该句柄只能从"已配对设备"的查询里得到；
//! 未配对的 LE 设备没有句柄，系统也没有提供"BLE 地址 → hDevice"的映射。
//! 因此这里走 WinRT（`Windows.Devices.Bluetooth`）：普通未打包的 Win32 进程在
//! Windows 10 15063+ 上无需 `bluetooth` capability、无需配对即可使用。
//!
//! # 连接流程
//!
//! 1. 在本线程调用 `RoInitialize(RO_INIT_MULTITHREADED)`（专用工作线程，非 UI 线程）；
//! 2. 用 `BluetoothLEAdvertisementWatcher`（Active 扫描）找 BS1：
//!    - 广播名包含 `BS1` / `Flydigi`（忽略大小写）；
//!    - 或本地名为空、但广播里带了 0xFFF0 服务（设备只在刚上电/刚断开的短窗口里
//!      广播名字，其余时间的广播只有服务 UUID，官方 App 也是按 UUID 认设备）；
//!    - 或地址等于用户设备的 MAC `50:54:7B:37:28:C5`、或上次成功连接过的地址
//!      （有多个疑似设备时按地址优先）；
//!    - RSSI 低于 -85 dBm 的广播直接忽略。
//!
//!    扫描必须先于连接：`BluetoothLEDevice::FromBluetoothAddressAsync` 只对
//!    "系统缓存里出现过"的设备有效，watcher 收到广播正是往系统缓存里填设备。
//! 3. `BluetoothLEDevice` → 0xFFF0 服务 → 0xFFF2 写特征值 / 0xFFF1 通知特征值；
//! 4. `GattSession::SetMaintainConnection(true)` 保活，避免系统自动断链；
//! 5. 写 CCCD 订阅 0xFFF1 通知；通知回调（系统线程）只把字节块塞进
//!    `std::sync::mpsc` 通道，由设备工作线程在 [`BleTransport::read_frame`] 里
//!    做粘包/拆包。
//!
//! # 对象生命周期（关键）
//!
//! watcher、BluetoothLEDevice、GattSession、GattDeviceService、两个
//! GattCharacteristic、两个事件委托都必须一直活到 [`BleTransport::close`]：
//! WinRT 对象一旦全部释放，系统会在很短时间内自动断开链路。它们全部集中在
//! [`ConnectCtx`] 里，由 [`BleTransport`] 持有；`Drop` 是兜底的、幂等的关闭。
//!
//! # 线程约定
//!
//! [`connect`] 内部用 `.join()` 阻塞等待 WinRT 异步操作完成，只能在设备工作线程
//! 上调用（`device::run` 就是这么用的），不能放在 UI 线程。通知回调由 WinRT 在
//! 任意线程池线程上投递，因此回调里只做 `mpsc::Sender::send`（`Sender` 是
//! `Send + Sync`）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEAdvertisementWatcherStoppedEventArgs, BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
    GattDeviceService, GattSession, GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{
    BluetoothAddressType, BluetoothCacheMode, BluetoothError, BluetoothLEDevice,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use crate::protocol::{self, Frame};
use crate::state::ConnKind;
use crate::transport::{ReadResult, Transport};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 控制服务：0000fff0-0000-1000-8000-00805f9b34fb
const SERVICE_UUID: GUID = GUID::from_u128(0x0000fff0_0000_1000_8000_00805f9b34fb);
/// 写入特征值（官方 App 用 ATT Write Command，即 WriteWithoutResponse）：0xFFF2
const WRITE_CHARACTERISTIC_UUID: GUID = GUID::from_u128(0x0000fff2_0000_1000_8000_00805f9b34fb);
/// 通知特征值：0xFFF1
const NOTIFY_CHARACTERISTIC_UUID: GUID = GUID::from_u128(0x0000fff1_0000_1000_8000_00805f9b34fb);

/// 用户这台 BS1 的 MAC（OUI 50:54:7B）。多个疑似设备时优先连它。
const PREFERRED_DEVICE_ADDRESS: u64 = 0x0000_5054_7B37_28C5;
const NO_ADDRESS: u64 = 0;
/// 上次成功连接的地址：进程内重连时直接优先命中它，不用等扫描筛选。
static LAST_CONNECTED_ADDRESS: AtomicU64 = AtomicU64::new(NO_ADDRESS);

/// 扫描总时长。
const SCAN_TIMEOUT: Duration = Duration::from_secs(8);
/// 扫描轮询间隔（扫描结果由 WinRT 线程写入共享表，这里轮询取走）。
const SCAN_POLL_INTERVAL: Duration = Duration::from_millis(40);
/// 带名字的广播出现后，再等一小会儿，看已知 MAC 的广播会不会出现（多个 BS1 时优先）。
const NAME_MATCH_GRACE: Duration = Duration::from_millis(1200);
/// 只带 0xFFF0、没有名字的广播，先等这么久，给带名字的广播优先机会；超时后仍用它连接。
const SERVICE_FALLBACK_DELAY: Duration = Duration::from_secs(3);
/// 低于该 RSSI 的广播不理会（官方 App 要求 ≥ -80，这里放宽到 -85）。
const RSSI_FLOOR: i16 = -85;

/// 打开 BluetoothLEDevice 的尝试次数（第一次可能刚好没进系统缓存）。
const CONNECT_ATTEMPTS: u32 = 2;
const CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(300);

/// 设备每 0.5 秒左右推一次 0xEF 状态；连续这么久没有任何通知就认为链路已死。
const READ_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
/// 粘包缓冲上限：超过还解析不出帧，说明是垃圾数据，按字节重新找帧头。
const MAX_ACCUMULATOR_BYTES: usize = 1024;
/// ATT 单次写入的保守上限（正常帧只有 5~16 字节，这里只是防御）。
const MAX_FRAME_BYTES: usize = 255;

const SCAN_TIMEOUT_MESSAGE: &str = "未发现 Flydigi BS1（请确认散热器已通电并处于蓝牙广播状态）";

type WatcherReceivedHandler =
    TypedEventHandler<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>;
type WatcherStoppedHandler =
    TypedEventHandler<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementWatcherStoppedEventArgs>;
type NotifyChangedHandler = TypedEventHandler<GattCharacteristic, GattValueChangedEventArgs>;

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 把 WinRT 错误拼成中文上下文。`Error` 的 `Display` 会带 HRESULT，便于排查。
fn win_err(context: &str, error: windows::core::Error) -> String {
    format!("{context}：{error}")
}

/// 无锁中毒处理的 `lock()`：回调线程 panic 不应该让传输层永久不可用。
fn lock_or_recover<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// WinRT 的 u64 地址是 48 位 MAC，按大端拼成 `50:54:7B:37:28:C5`。
fn format_mac(address: u64) -> String {
    let bytes = address.to_be_bytes();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]
    )
}

/// 广播名匹配：官方 App 匹配 "Flydigi BS1"，这里放宽为包含 `BS1` 或 `Flydigi`（忽略大小写）。
fn is_bs1_advertised_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("bs1") || lower.contains("flydigi")
}

fn gatt_status_text(status: GattCommunicationStatus) -> &'static str {
    if status == GattCommunicationStatus::Success {
        "成功"
    } else if status == GattCommunicationStatus::Unreachable {
        "设备无响应（可能已关机、超出范围，或被手机 App 等其他设备占用）"
    } else if status == GattCommunicationStatus::ProtocolError {
        "蓝牙协议错误"
    } else if status == GattCommunicationStatus::AccessDenied {
        "蓝牙访问被拒绝（设备可能已被其他程序占用）"
    } else {
        "未知蓝牙错误"
    }
}

fn bluetooth_error_text(error: BluetoothError) -> String {
    if error == BluetoothError::RadioNotAvailable {
        "蓝牙适配器不可用（请确认电脑蓝牙已打开）".to_string()
    } else if error == BluetoothError::ResourceInUse {
        "蓝牙资源被占用（请稍后重试）".to_string()
    } else if error == BluetoothError::DisabledByPolicy {
        "蓝牙已被系统策略禁用".to_string()
    } else if error == BluetoothError::DisabledByUser {
        "蓝牙已被禁用".to_string()
    } else if error == BluetoothError::NotSupported {
        "此电脑不支持低功耗蓝牙".to_string()
    } else if error == BluetoothError::ConsentRequired {
        "系统要求授予蓝牙权限".to_string()
    } else if error == BluetoothError::DeviceNotConnected {
        "蓝牙设备未连接".to_string()
    } else {
        format!("蓝牙错误（代码 {}）", error.0)
    }
}

/// 从粘包缓冲里取出一帧（裸帧，无 Report ID）。
///
/// BLE 通知可能把一帧拆成多个通知，也可能一次通知里带多帧；这里统一用
/// `Vec<u8>` 累积，并且：
/// * 先找 `5A A5` 帧头，丢掉它之前的所有字节（通知里可能带前缀垃圾）；
/// * 只把**校验和正确**的帧交出去，校验失败的"假帧头"只丢一个字节后继续重扫，
///   避免噪声里偶然出现的 5A A5 把后面真正的帧吃掉；
/// * 长度字段非法（< 2）时同样只丢一个字节并继续重扫。
///
/// 返回 `None` 表示当前缓冲还不够一帧（或全是垃圾），调用方应继续等通知。
fn extract_frame(buffer: &mut Vec<u8>) -> Option<Frame> {
    loop {
        match find_frame_magic(buffer) {
            Some(0) => {}
            Some(offset) => {
                buffer.drain(..offset);
            }
            None => {
                drop_garbage(buffer);
                return None;
            }
        }

        match protocol::parse_frame(buffer) {
            Some(frame) if frame.checksum_ok => {
                buffer.drain(..frame.offset + frame.raw.len());
                return Some(frame);
            }
            Some(_) => {
                // 校验和不对：这不是真帧头，丢掉一个字节后继续找下一个 5A A5。
                buffer.drain(..1);
                continue;
            }
            None => {
                // 帧头存在但还不完整。长度字段非法则说明是假帧头。
                if buffer.len() >= 4 && (buffer[3] as usize) < 2 {
                    buffer.drain(..1);
                    continue;
                }
                // 攒了超过一帧上限还解析不出，只能是垃圾，按字节重扫。
                if buffer.len() > MAX_ACCUMULATOR_BYTES {
                    buffer.drain(..1);
                    continue;
                }
                return None;
            }
        }
    }
}

fn find_frame_magic(buffer: &[u8]) -> Option<usize> {
    if buffer.len() < 2 {
        return None;
    }
    buffer
        .windows(2)
        .position(|pair| pair[0] == protocol::MAGIC0 && pair[1] == protocol::MAGIC1)
}

/// 没有帧头时只保留末尾一个 `0x5A`（下次通知可能从 `0xA5` 开始），其余全丢。
fn drop_garbage(buffer: &mut Vec<u8>) {
    if buffer.last() == Some(&protocol::MAGIC0) {
        buffer.clear();
        buffer.push(protocol::MAGIC0);
    } else {
        buffer.clear();
    }
}

// ---------------------------------------------------------------------------
// COM / WinRT apartment
// ---------------------------------------------------------------------------

/// 配对 `RoInitialize` / `RoUninitialize`。
///
/// `RoUninitialize` 必须回到初始化它的那个线程调用，所以记录线程 id；`Drop`
/// 发现自己在别的线程上就跳过（不会去注销别人的 apartment）。
struct RoApartment {
    thread: std::thread::ThreadId,
}

impl RoApartment {
    fn init() -> Result<Self, String> {
        // SAFETY: 在即将执行 WinRT 调用的线程上调用，参数是合法的 RO_INIT_TYPE。
        // 成功后由本结构的 Drop 在同一个线程上配对 RoUninitialize。
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .map_err(|error| win_err("初始化 WinRT 运行环境失败", error))?;
        Ok(Self {
            thread: std::thread::current().id(),
        })
    }
}

impl Drop for RoApartment {
    fn drop(&mut self) {
        if std::thread::current().id() == self.thread {
            // SAFETY: 本线程此前成功调用过 RoInitialize，这里配对注销一次。
            unsafe { RoUninitialize() };
        }
    }
}

// ---------------------------------------------------------------------------
// 事件委托保活盒
// ---------------------------------------------------------------------------

/// WinRT 事件委托的保活盒。
///
/// windows 0.62 生成的 `TypedEventHandler` 内部持有 `IUnknown`，而
/// `IUnknown` 没有实现 `Send`，所以委托对象在类型层面不是 `Send` 的；但
/// [`Transport`] 要求 `Send`。委托对象本身是 agile COM 对象（生成的
/// `QueryInterface` 会接受 `IAgileObject`），本模块也只在注册/注销时通过
/// 本线程访问它；回调闭包自身要求 `Send`，并且只向 `mpsc::Sender` 或
/// `Mutex` 里写数据。因此这里手动标记 `Send` 是安全的。
struct LiveHandler<T>(T);

impl<T> LiveHandler<T> {
    fn new(handler: T) -> Self {
        Self(handler)
    }
}

impl<T> std::ops::Deref for LiveHandler<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

// SAFETY: 见 `LiveHandler` 的类型注释——委托是 agile COM 对象，本盒子只用于
// 保活与在同线程注册/注销，不跨线程调用其方法；闭包本身满足 Send。
unsafe impl<T> Send for LiveHandler<T> {}

// ---------------------------------------------------------------------------
// 广播扫描
// ---------------------------------------------------------------------------

/// 扫描筛选的结果。
#[derive(Clone, Debug)]
struct FoundDevice {
    address: u64,
    /// `BluetoothAddressType` 未知（旧系统拿不到）时用 `None`，走不带类型的连接入口。
    address_type: Option<BluetoothAddressType>,
    /// 广播里的本地名；为空表示只按 0xFFF0 服务匹配到。
    name: String,
    /// 最强一次广播的 RSSI，用于候选排序。
    rssi: i16,
}

/// 同一个地址的多条广播（普通广播 + 扫描响应）会分开投递，这里按地址合并。
struct Candidate {
    address_type: Option<BluetoothAddressType>,
    name: String,
    has_service_fff0: bool,
    name_match: bool,
    /// 带了别的名字 ⇒ 明确不是 BS1，不参与后备候选。
    disqualified: bool,
    rssi: i16,
    first_seen: Option<Instant>,
}

impl Default for Candidate {
    fn default() -> Self {
        Self {
            address_type: None,
            name: String::new(),
            has_service_fff0: false,
            name_match: false,
            disqualified: false,
            rssi: i16::MIN,
            first_seen: None,
        }
    }
}

struct ScanCollector {
    start: Instant,
    candidates: HashMap<u64, Candidate>,
    /// 命中已知 MAC 时立即定下目标，不再等待。
    matched: Option<FoundDevice>,
}

impl ScanCollector {
    fn new(start: Instant) -> Self {
        Self {
            start,
            candidates: HashMap::new(),
            matched: None,
        }
    }

    fn offer(
        &mut self,
        address: u64,
        address_type: Option<BluetoothAddressType>,
        name: &str,
        has_service_fff0: bool,
        rssi: i16,
        now: Instant,
    ) {
        if self.matched.is_some() {
            return;
        }
        {
            let candidate = self.candidates.entry(address).or_default();
            if candidate.first_seen.is_none() {
                candidate.first_seen = Some(now);
            }
            if candidate.address_type.is_none() {
                candidate.address_type = address_type;
            }
            if !name.is_empty() {
                if candidate.name.is_empty() {
                    candidate.name = name.to_string();
                }
                if is_bs1_advertised_name(name) {
                    candidate.name_match = true;
                } else {
                    // 官方 App 只认 BS1/BS2/BS2 Pro 的广播名；带了别的名字的显然不是目标。
                    candidate.disqualified = true;
                }
            }
            if has_service_fff0 {
                candidate.has_service_fff0 = true;
            }
            candidate.rssi = candidate.rssi.max(rssi);
        }

        if Self::is_known_address(address) {
            self.matched = self.build_found(address);
        }
    }

    /// 已知 MAC（用户设备或上次连过的）时立即连接。
    fn is_known_address(address: u64) -> bool {
        if address == PREFERRED_DEVICE_ADDRESS {
            return true;
        }
        let last = LAST_CONNECTED_ADDRESS.load(Ordering::Relaxed);
        last != NO_ADDRESS && address == last
    }

    /// 扫描过程中的判定：已知 MAC 立即命中；带名字的广播等一小会儿再命中；
    /// 只有服务 UUID 的候选再等更久，避免把共用 0xFFF0 的杂牌设备当成 BS1。
    fn best(&mut self, now: Instant) -> Option<FoundDevice> {
        if let Some(found) = self.matched.take() {
            return Some(found);
        }
        let elapsed = now.saturating_duration_since(self.start);
        if elapsed >= NAME_MATCH_GRACE {
            if let Some(found) = self.earliest(true) {
                return Some(found);
            }
        }
        if elapsed >= SERVICE_FALLBACK_DELAY {
            if let Some(found) = self.earliest(false) {
                return Some(found);
            }
        }
        None
    }

    /// 扫描超时前最后一次机会：不再等服务窗口，有名/无名候选都接受。
    fn take_any(&mut self) -> Option<FoundDevice> {
        if let Some(found) = self.matched.take() {
            return Some(found);
        }
        self.earliest(true).or_else(|| self.earliest(false))
    }

    /// 按"最早出现"取候选（同一时刻取信号更强的）。`want_name = true` 取带名字的
    /// BS1 广播；`false` 取只有 0xFFF0、没有名字的后备候选。
    fn earliest(&self, want_name: bool) -> Option<FoundDevice> {
        let mut best: Option<(Instant, u64, i16)> = None;
        for (address, candidate) in &self.candidates {
            if candidate.disqualified {
                continue;
            }
            let eligible = if want_name {
                candidate.name_match
            } else {
                candidate.has_service_fff0 && candidate.name.is_empty()
            };
            if !eligible {
                continue;
            }
            let Some(first_seen) = candidate.first_seen else {
                continue;
            };
            let better = match best {
                None => true,
                Some((best_time, _, best_rssi)) => {
                    first_seen < best_time || (first_seen == best_time && candidate.rssi > best_rssi)
                }
            };
            if better {
                best = Some((first_seen, *address, candidate.rssi));
            }
        }
        let (_, address, _) = best?;
        self.build_found(address)
    }

    fn build_found(&self, address: u64) -> Option<FoundDevice> {
        let candidate = self.candidates.get(&address)?;
        Some(FoundDevice {
            address,
            address_type: candidate.address_type,
            name: candidate.name.clone(),
            rssi: candidate.rssi,
        })
    }
}

/// 扫描结束后仍然保留的 watcher 与事件委托。
///
/// 需求上要求 watcher 在会话期间一直活着（它也是把设备写进系统缓存的功臣）；
/// 这里在 `close()` 时显式 `Stop` 并注销回调，对象本身随 `ConnectCtx` 一起释放。
struct ScanArtifacts {
    watcher: Option<BluetoothLEAdvertisementWatcher>,
    received_handler: Option<LiveHandler<WatcherReceivedHandler>>,
    stopped_handler: Option<LiveHandler<WatcherStoppedHandler>>,
    received_token: Option<i64>,
    stopped_token: Option<i64>,
}

impl Drop for ScanArtifacts {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.Stop();
            if let Some(token) = self.received_token.take() {
                let _ = watcher.RemoveReceived(token);
            }
            if let Some(token) = self.stopped_token.take() {
                let _ = watcher.RemoveStopped(token);
            }
        }
        self.received_handler = None;
        self.stopped_handler = None;
    }
}

/// 扫描 BS1：返回仍然存活的 watcher 以及筛出来的设备。
fn scan_for_bs1() -> Result<(ScanArtifacts, FoundDevice), String> {
    let watcher = BluetoothLEAdvertisementWatcher::new()
        .map_err(|error| win_err("无法创建蓝牙扫描器（此电脑可能不支持低功耗蓝牙）", error))?;
    watcher
        .SetScanningMode(BluetoothLEScanningMode::Active)
        .map_err(|error| win_err("设置蓝牙扫描模式失败", error))?;
    // Win10 2004+ 才支持扩展广播；旧系统返回错误即可，普通广播足以发现 BS1。
    let _ = watcher.SetAllowExtendedAdvertisements(true);

    let start = Instant::now();
    let collector = Arc::new(Mutex::new(ScanCollector::new(start)));
    // 扫描被系统停止时（蓝牙被关掉/被禁用）把原因带出来，避免只报"超时"。
    let scan_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let collector_for_callback = Arc::clone(&collector);
    let received_handler = LiveHandler::new(
        TypedEventHandler::<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>::new(
            move |_sender, args| -> windows::core::Result<()> {
                if let Some(args) = args.as_ref() {
                    let rssi = args.RawSignalStrengthInDBm().unwrap_or(-127);
                    if rssi >= RSSI_FLOOR {
                        if let Ok(address) = args.BluetoothAddress() {
                            let address_type = args
                                .BluetoothAddressType()
                                .ok()
                                .filter(|kind| *kind != BluetoothAddressType::Unspecified);
                            let mut name = String::new();
                            let mut has_service_fff0 = false;
                            if let Ok(advertisement) = args.Advertisement() {
                                if let Ok(local_name) = advertisement.LocalName() {
                                    name = local_name.to_string_lossy();
                                }
                                if let Ok(service_uuids) = advertisement.ServiceUuids() {
                                    let count = service_uuids.Size().unwrap_or(0);
                                    for index in 0..count {
                                        if let Ok(uuid) = service_uuids.GetAt(index) {
                                            if uuid == SERVICE_UUID {
                                                has_service_fff0 = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            // 普通广播与扫描响应可能分两条到达，按地址合并。
                            lock_or_recover(&collector_for_callback).offer(
                                address,
                                address_type,
                                &name,
                                has_service_fff0,
                                rssi,
                                Instant::now(),
                            );
                        }
                    }
                }
                Ok(())
            },
        ),
    );

    let error_for_callback = Arc::clone(&scan_error);
    let stopped_handler = LiveHandler::new(
        TypedEventHandler::<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementWatcherStoppedEventArgs,
        >::new(move |_sender, args| -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                if let Ok(error) = args.Error() {
                    // 我们自己 Stop() 时也会收到 Stopped(Success)，那不算错误。
                    if error != BluetoothError::Success {
                        *lock_or_recover(&error_for_callback) = Some(bluetooth_error_text(error));
                    }
                }
            }
            Ok(())
        }),
    );

    let received_token = watcher
        .Received(&*received_handler)
        .map_err(|error| win_err("注册蓝牙广播回调失败", error))?;
    let stopped_token = watcher
        .Stopped(&*stopped_handler)
        .map_err(|error| win_err("注册蓝牙扫描停止回调失败", error))?;

    watcher
        .Start()
        .map_err(|error| win_err("启动蓝牙扫描失败（请确认电脑蓝牙已打开）", error))?;

    let deadline = start + SCAN_TIMEOUT;
    let found = loop {
        if let Some(error) = lock_or_recover(&scan_error).take() {
            let _ = watcher.Stop();
            return Err(error);
        }
        let matched = lock_or_recover(&collector).best(Instant::now());
        if let Some(found) = matched {
            break found;
        }
        if Instant::now() >= deadline {
            let fallback = lock_or_recover(&collector).take_any();
            match fallback {
                Some(found) => break found,
                None => {
                    let _ = watcher.Stop();
                    return Err(SCAN_TIMEOUT_MESSAGE.to_string());
                }
            }
        }
        std::thread::sleep(SCAN_POLL_INTERVAL);
    };

    // 找到目标后不再扫描，但 watcher 对象保留到会话结束（它已经把设备写进系统缓存）。
    let _ = watcher.Stop();

    Ok((
        ScanArtifacts {
            watcher: Some(watcher),
            received_handler: Some(received_handler),
            stopped_handler: Some(stopped_handler),
            received_token: Some(received_token),
            stopped_token: Some(stopped_token),
        },
        found,
    ))
}

// ---------------------------------------------------------------------------
// 打开 GATT 通路
// ---------------------------------------------------------------------------

/// `BluetoothLEDevice::FromBluetoothAddressAsync` 只对系统缓存里出现过的设备有效，
/// 所以这里最多试两次（刚扫描到的设备偶尔第一次还没进缓存）。
fn open_device(found: &FoundDevice) -> Result<BluetoothLEDevice, String> {
    let mut last_error = String::new();
    for attempt in 0..CONNECT_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(CONNECT_RETRY_PAUSE);
        }
        let operation = match found.address_type {
            Some(address_type) if address_type != BluetoothAddressType::Unspecified => {
                BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
                    found.address,
                    address_type,
                )
            }
            _ => BluetoothLEDevice::FromBluetoothAddressAsync(found.address),
        };
        match operation.and_then(|operation| operation.join()) {
            Ok(device) => return Ok(device),
            Err(error) => last_error = error.to_string(),
        }
    }
    Err(format!(
        "连接 Flydigi BS1（{}，信号 {} dBm）失败：{last_error}。\
         请确认散热器已开机、在蓝牙范围内，且没有被手机 App 或其他设备连接",
        format_mac(found.address),
        found.rssi
    ))
}

/// 找 0xFFF0 服务：先按 UUID 查（Uncached），失败再枚举全部服务按 UUID 过滤。
fn find_service(device: &BluetoothLEDevice) -> Result<GattDeviceService, String> {
    if let Ok(operation) =
        device.GetGattServicesForUuidWithCacheModeAsync(SERVICE_UUID, BluetoothCacheMode::Uncached)
    {
        if let Ok(result) = operation.join() {
            let status_ok = result
                .Status()
                .map(|status| status == GattCommunicationStatus::Success)
                .unwrap_or(false);
            if status_ok {
                if let Ok(services) = result.Services() {
                    if services.Size().unwrap_or(0) > 0 {
                        if let Ok(service) = services.GetAt(0) {
                            return Ok(service);
                        }
                    }
                }
            }
        }
    }

    let result = device
        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| win_err("枚举蓝牙服务失败", error))?
        .join()
        .map_err(|error| win_err("枚举蓝牙服务失败", error))?;
    let status = result
        .Status()
        .map_err(|error| win_err("读取蓝牙服务状态失败", error))?;
    if status != GattCommunicationStatus::Success {
        return Err(format!("枚举蓝牙服务失败：{}", gatt_status_text(status)));
    }
    let services = result
        .Services()
        .map_err(|error| win_err("读取蓝牙服务列表失败", error))?;
    let count = services.Size().unwrap_or(0);
    for index in 0..count {
        if let Ok(service) = services.GetAt(index) {
            if service.Uuid().map(|uuid| uuid == SERVICE_UUID).unwrap_or(false) {
                return Ok(service);
            }
        }
    }
    Err("已连接到 Flydigi BS1，但未找到 0xFFF0 控制服务（设备可能被手机 App 占用，\
         请先断开手机连接后重试）"
        .to_string())
}

/// 找特征值：先按 UUID 查（Uncached），失败再枚举该服务的全部特征值按 UUID 过滤。
fn find_characteristic(
    service: &GattDeviceService,
    uuid: GUID,
    what: &str,
) -> Result<GattCharacteristic, String> {
    if let Ok(operation) =
        service.GetCharacteristicsForUuidWithCacheModeAsync(uuid, BluetoothCacheMode::Uncached)
    {
        if let Ok(result) = operation.join() {
            let status_ok = result
                .Status()
                .map(|status| status == GattCommunicationStatus::Success)
                .unwrap_or(false);
            if status_ok {
                if let Ok(characteristics) = result.Characteristics() {
                    if characteristics.Size().unwrap_or(0) > 0 {
                        if let Ok(characteristic) = characteristics.GetAt(0) {
                            return Ok(characteristic);
                        }
                    }
                }
            }
        }
    }

    let result = service
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| win_err("枚举蓝牙特征值失败", error))?
        .join()
        .map_err(|error| win_err("枚举蓝牙特征值失败", error))?;
    let status = result
        .Status()
        .map_err(|error| win_err("读取蓝牙特征值状态失败", error))?;
    if status != GattCommunicationStatus::Success {
        return Err(format!(
            "枚举蓝牙特征值失败：{}",
            gatt_status_text(status)
        ));
    }
    let characteristics = result
        .Characteristics()
        .map_err(|error| win_err("读取蓝牙特征值列表失败", error))?;
    let count = characteristics.Size().unwrap_or(0);
    for index in 0..count {
        if let Ok(characteristic) = characteristics.GetAt(index) {
            if characteristic
                .Uuid()
                .map(|characteristic_uuid| characteristic_uuid == uuid)
                .unwrap_or(false)
            {
                return Ok(characteristic);
            }
        }
    }
    Err(format!("Flydigi BS1 缺少{what}特征值，无法继续通信"))
}

/// 所有需要保活的 WinRT 对象。
///
/// 这些对象只要还有一个活着，链路就仍然可用；全部释放后系统会自动断开，
/// 因此它们必须和 [`BleTransport`] 同寿命。
struct ConnectCtx {
    scan: Option<ScanArtifacts>,
    device: Option<BluetoothLEDevice>,
    session: Option<GattSession>,
    service: Option<GattDeviceService>,
    write_char: Option<GattCharacteristic>,
    notify_char: Option<GattCharacteristic>,
    /// 通知回调委托：ValueChanged 注册后必须保持存活。
    notify_handler: Option<LiveHandler<NotifyChangedHandler>>,
    /// ValueChanged 的注册 token，Close 时用它注销。
    notify_token: Option<i64>,
    address: u64,
    name: String,
}

impl ConnectCtx {
    /// 按"事件 → 会话 → 特征值 → 服务 → 设备"的顺序释，尽可能不让正在派发的
    /// 通知回调踩到已释放的对象。
    fn shutdown(&mut self) {
        let notify_token = self.notify_token.take();
        if let (Some(notify_char), Some(token)) = (self.notify_char.clone(), notify_token) {
            let _ = notify_char.RemoveValueChanged(token);
        }
        self.notify_handler = None;

        // 停掉扫描并注销广播回调（watcher 对象本身随本结构释放）。
        self.scan = None;

        self.write_char = None;
        self.notify_char = None;

        if let Some(session) = self.session.take() {
            let _ = session.SetMaintainConnection(false);
            let _ = session.Close();
        }
        if let Some(service) = self.service.take() {
            let _ = service.Close();
        }
        // 释放最后一个 device 引用 ⇒ 系统断开链路。
        self.device = None;
    }
}

impl Drop for ConnectCtx {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 打开设备、服务、特征值，订阅通知，返回仍然存活的上下文与通知接收端。
fn open_gatt(
    found: &FoundDevice,
    scan: ScanArtifacts,
) -> Result<(ConnectCtx, Receiver<Vec<u8>>), String> {
    let device = open_device(found)?;

    let device_id = device
        .BluetoothDeviceId()
        .map_err(|error| win_err("获取蓝牙设备 ID 失败", error))?;
    let session = GattSession::FromDeviceIdAsync(&device_id)
        .map_err(|error| win_err("建立蓝牙会话失败", error))?
        .join()
        .map_err(|error| win_err("建立蓝牙会话失败（设备可能正被其他设备连接）", error))?;
    // 维持连接：否则 WinRT 在我们不再主动操作后会把链路挂起/断开。
    // 旧系统不支持时忽略错误，后面靠读写失败来发现断链。
    let _ = session.SetMaintainConnection(true);
    // 半途失败时要用它复位 MaintainConnection；setup 闭包会把 session 移进 ConnectCtx。
    let session_for_cleanup = session.clone();

    let setup = (|| -> Result<(ConnectCtx, Receiver<Vec<u8>>), String> {
        let service = find_service(&device)?;
        let write_char = find_characteristic(&service, WRITE_CHARACTERISTIC_UUID, "写入(FFF2)")?;
        let notify_char = find_characteristic(&service, NOTIFY_CHARACTERISTIC_UUID, "通知(FFF1)")?;

        // 先写 CCCD 订阅，再注册 ValueChanged，确保订阅生效后才开始收通知。
        // 通知特征值的数据本身没有 Report ID 前缀。
        let status = notify_char
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .map_err(|error| win_err("发起状态通知订阅失败", error))?
            .join()
            .map_err(|error| win_err("状态通知订阅未完成", error))?;
        if status != GattCommunicationStatus::Success {
            return Err(format!("开启状态通知失败：{}", gatt_status_text(status)));
        }

        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        let notify_handler = LiveHandler::new(
            TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
                move |_sender, args| -> windows::core::Result<()> {
                    if let Some(args) = args.as_ref() {
                        if let Ok(buffer) = args.CharacteristicValue() {
                            if let Ok(reader) = DataReader::FromBuffer(&buffer) {
                                let length = reader.UnconsumedBufferLength().unwrap_or(0) as usize;
                                if length > 0 {
                                    let mut bytes = vec![0u8; length];
                                    if reader.ReadBytes(&mut bytes).is_ok() {
                                        // 回调在 WinRT 线程池线程上执行，Sender 是 Send+Sync，
                                        // 这里只做投递，粘包/拆包交给工作线程。
                                        let _ = sender.send(bytes);
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ),
        );
        let notify_token = notify_char
            .ValueChanged(&*notify_handler)
            .map_err(|error| win_err("注册状态通知回调失败", error))?;

        Ok((
            ConnectCtx {
                scan: Some(scan),
                device: Some(device),
                session: Some(session),
                service: Some(service),
                write_char: Some(write_char),
                notify_char: Some(notify_char),
                notify_handler: Some(notify_handler),
                notify_token: Some(notify_token),
                address: found.address,
                name: found.name.clone(),
            },
            receiver,
        ))
    })();

    match setup {
        Ok(result) => {
            LAST_CONNECTED_ADDRESS.store(found.address, Ordering::Relaxed);
            Ok(result)
        }
        Err(error) => {
            // 半途失败：把 MaintainConnection 复位并关闭会话，别把设备占着。
            let _ = session_for_cleanup.SetMaintainConnection(false);
            let _ = session_for_cleanup.Close();
            Err(error)
        }
    }
}

// ---------------------------------------------------------------------------
// 传输层
// ---------------------------------------------------------------------------

/// BLE 传输实现。
pub struct BleTransport {
    /// 全部 WinRT 对象；`close()` 时整体释放。
    ctx: Option<ConnectCtx>,
    /// RoInitialize/RoUninitialize 配对守卫。
    apartment: Option<RoApartment>,
    /// 通知字节块（WinRT 回调线程 → 设备工作线程）。
    notifications: Receiver<Vec<u8>>,
    /// 粘包/拆包缓冲。
    accumulator: Vec<u8>,
    /// 已知链路失效：写失败(Unreachable)或通知断流后置位，`read_frame` 立即返回 Closed。
    dead: bool,
    closed: bool,
    /// 最近一次收到通知的时间，用于断流判定。
    last_notification: Instant,
    /// 设备地址（显示用；关闭后仍保留，便于界面显示上次设备）。
    address: Option<u64>,
    /// 广播里的设备名（可能为空，表示只按 0xFFF0 服务匹配到）。
    name: String,
}

impl BleTransport {
    fn new(ctx: ConnectCtx, notifications: Receiver<Vec<u8>>, apartment: RoApartment) -> Self {
        Self {
            address: Some(ctx.address),
            name: ctx.name.clone(),
            ctx: Some(ctx),
            apartment: Some(apartment),
            notifications,
            accumulator: Vec::new(),
            dead: false,
            closed: false,
            last_notification: Instant::now(),
        }
    }

    fn take_frame(&mut self) -> Option<Frame> {
        extract_frame(&mut self.accumulator)
    }
}

impl Transport for BleTransport {
    fn kind(&self) -> ConnKind {
        ConnKind::Ble
    }

    fn device_label(&self) -> String {
        match (self.name.is_empty(), self.address) {
            (false, Some(address)) => format!("{} ({})", self.name, format_mac(address)),
            (true, Some(address)) => format!("Flydigi BS1 ({})", format_mac(address)),
            (false, None) => self.name.clone(),
            (true, None) => "BS1 (BLE)".to_string(),
        }
    }

    fn read_frame(&mut self, timeout: Duration) -> ReadResult {
        if self.closed || self.dead {
            return ReadResult::Closed;
        }

        // 上一次通知里剩下的完整帧先交出去（一次通知可能带多帧）。
        if let Some(frame) = self.take_frame() {
            return ReadResult::Frame(frame);
        }

        let timeout = timeout.min(Duration::from_secs(60));
        let deadline = Instant::now().checked_add(timeout);
        loop {
            if self.closed || self.dead {
                return ReadResult::Closed;
            }
            if self.last_notification.elapsed() >= READ_SILENCE_TIMEOUT {
                // 设备正常时约每 0.5 秒推一次状态；这么久没有通知说明链路已死。
                self.dead = true;
                return ReadResult::Closed;
            }

            let now = Instant::now();
            let Some(deadline) = deadline else {
                return ReadResult::Timeout;
            };
            if now >= deadline {
                return ReadResult::Timeout;
            }
            let remaining = deadline - now;
            let silence_remaining = READ_SILENCE_TIMEOUT.saturating_sub(self.last_notification.elapsed());
            let mut wait = remaining.min(silence_remaining);
            if wait.is_zero() {
                wait = Duration::from_millis(1);
            }

            match self.notifications.recv_timeout(wait) {
                Ok(chunk) => {
                    self.last_notification = Instant::now();
                    if !chunk.is_empty() {
                        self.accumulator.extend_from_slice(&chunk);
                    }
                    if let Some(frame) = self.take_frame() {
                        return ReadResult::Frame(frame);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // 回调委托被释放 ⇒ 链路一定已经不可用。
                    self.dead = true;
                    return ReadResult::Closed;
                }
            }
        }
    }

    fn write_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        if frame.is_empty() {
            return Err("拒绝发送空的蓝牙帧".to_string());
        }
        if frame.len() > MAX_FRAME_BYTES {
            return Err("蓝牙帧过长，无法发送".to_string());
        }
        if self.closed {
            return Err("蓝牙连接已关闭".to_string());
        }
        if self.dead {
            return Err("蓝牙链路已断开".to_string());
        }

        // 克隆一份特征值引用，避免持有 ctx 的借用期间修改 self.dead。
        let write_char = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.write_char.clone())
            .ok_or_else(|| "蓝牙连接已释放".to_string())?;

        let buffer = make_buffer(frame)?;

        // 官方 App 用 ATT Write Command（WriteWithoutResponse）；个别系统/配对状态下
        // 会返回 AccessDenied，此时回退一次带响应写。
        let mut status = write_once(&write_char, &buffer, GattWriteOption::WriteWithoutResponse)?;
        if status == GattCommunicationStatus::AccessDenied {
            status = write_once(&write_char, &buffer, GattWriteOption::WriteWithResponse)?;
        }

        if status == GattCommunicationStatus::Success {
            return Ok(());
        }
        if status == GattCommunicationStatus::Unreachable {
            // 让下一次 read_frame 立刻返回 Closed，交给 device.rs 走重连。
            self.dead = true;
            return Err("蓝牙链路已断开（设备可能已关机或超出范围）".to_string());
        }
        Err(format!("蓝牙写入失败：{}", gatt_status_text(status)))
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.dead = true;
        // 释放全部 WinRT 对象（事件注销 → watcher 停止 → 会话关闭 → 设备释放），
        // 最后一个 device 引用释放后系统自动断链。
        let ctx = self.ctx.take();
        drop(ctx);
        // 之后才注销本线程的 WinRT apartment（Drop 会检查线程 id）。
        self.apartment = None;
        self.accumulator.clear();
    }
}

impl Drop for BleTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// 把裸帧字节封成 WinRT 的 `IBuffer`。
fn make_buffer(bytes: &[u8]) -> Result<IBuffer, String> {
    let writer = DataWriter::new().map_err(|error| win_err("创建蓝牙写入缓冲区失败", error))?;
    writer
        .WriteBytes(bytes)
        .map_err(|error| win_err("写入蓝牙缓冲区失败", error))?;
    writer
        .DetachBuffer()
        .map_err(|error| win_err("取出蓝牙写入缓冲区失败", error))
}

/// 发一次写请求并等待结果状态。
fn write_once(
    characteristic: &GattCharacteristic,
    buffer: &IBuffer,
    option: GattWriteOption,
) -> Result<GattCommunicationStatus, String> {
    let result = characteristic
        .WriteValueWithResultAndOptionAsync(buffer, option)
        .map_err(|error| win_err("发起蓝牙写入失败", error))?
        .join()
        .map_err(|error| win_err("蓝牙写入未完成", error))?;
    result
        .Status()
        .map_err(|error| win_err("读取蓝牙写入结果失败", error))
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 扫描并连接 Flydigi BS1，返回可用的 BLE 传输层。
///
/// 该函数会阻塞数秒（扫描最多 8 秒 + 建立 GATT 连接），只能在设备工作线程上调用。
pub fn connect() -> Result<Box<dyn Transport>, String> {
    let apartment = RoApartment::init()?;
    let (scan, found) = scan_for_bs1()?;
    let (ctx, notifications) = open_gatt(&found, scan)?;
    Ok(Box::new(BleTransport::new(ctx, notifications, apartment)))
}

// ---------------------------------------------------------------------------
// 单元测试（纯逻辑，不碰 WinRT）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn status_frame(rpm: u16) -> Vec<u8> {
        let payload = [
            0x68, 0x02, 0x01, rpm as u8, (rpm >> 8) as u8, rpm as u8, (rpm >> 8) as u8,
        ];
        protocol::build_frame(0xEF, &payload)
    }

    #[test]
    fn mac_formatting() {
        assert_eq!(format_mac(0x5054_7B37_28C5), "50:54:7B:37:28:C5");
        assert_eq!(format_mac(0x0000_0000_0001), "00:00:00:00:00:01");
    }

    #[test]
    fn advertisement_name_matching() {
        assert!(is_bs1_advertised_name("Flydigi BS1"));
        assert!(is_bs1_advertised_name("BS1"));
        assert!(is_bs1_advertised_name("flydigi bs1"));
        // 官方 App 同时支持 BS1/BS2/BS2 Pro，协议相同，所以 "Flydigi" 系列都接受。
        assert!(is_bs1_advertised_name("Flydigi BS2"));
        assert!(!is_bs1_advertised_name(""));
        assert!(!is_bs1_advertised_name("Mi Band 7"));
    }

    #[test]
    fn extract_single_frame() {
        let mut buffer = status_frame(1300);
        let frame = extract_frame(&mut buffer).expect("frame");
        assert_eq!(frame.command, 0xEF);
        assert_eq!(frame.payload.len(), 7);
        assert!(buffer.is_empty());
        assert!(extract_frame(&mut buffer).is_none());
    }

    #[test]
    fn extract_frame_split_across_notifications() {
        let frame = status_frame(900);
        let (first, second) = frame.split_at(3);
        let mut buffer = first.to_vec();
        assert!(extract_frame(&mut buffer).is_none(), "半帧不应被解析出来");
        buffer.extend_from_slice(second);
        let parsed = extract_frame(&mut buffer).expect("frame");
        assert_eq!(parsed.command, 0xEF);
        assert!(parsed.checksum_ok);
    }

    #[test]
    fn extract_two_frames_from_one_notification() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&status_frame(800));
        buffer.extend_from_slice(&status_frame(1200));
        let first = extract_frame(&mut buffer).expect("first");
        let second = extract_frame(&mut buffer).expect("second");
        assert_eq!(u16::from_le_bytes([first.payload[3], first.payload[4]]), 800);
        assert_eq!(u16::from_le_bytes([second.payload[3], second.payload[4]]), 1200);
        assert!(buffer.is_empty());
    }

    #[test]
    fn extract_frame_skips_leading_garbage() {
        let mut buffer = vec![0x00, 0xFF, 0x12];
        buffer.extend_from_slice(&status_frame(600));
        let frame = extract_frame(&mut buffer).expect("frame");
        assert_eq!(frame.command, 0xEF);
        assert!(buffer.is_empty());
    }

    #[test]
    fn extract_frame_resyncs_after_bad_checksum() {
        let mut broken = status_frame(500);
        let last = broken.len() - 1;
        broken[last] ^= 0xFF;
        let mut buffer = broken;
        assert!(extract_frame(&mut buffer).is_none(), "校验失败的帧不应交出");
        assert!(buffer.len() <= 1, "缓冲应被重新同步，不应无限增长");
    }

    #[test]
    fn extract_frame_keeps_half_magic() {
        let mut buffer = vec![0x11, 0x22, protocol::MAGIC0];
        assert!(extract_frame(&mut buffer).is_none());
        assert_eq!(buffer, vec![protocol::MAGIC0]);
    }

    #[test]
    fn extract_frame_handles_checksum_bytes_that_look_like_magic() {
        // 真实状态帧 payload 尾部就带 5A D6 C7，确认不会被误当成帧头。
        let frame = status_frame(1300);
        let mut buffer = frame.clone();
        buffer.extend_from_slice(&frame);
        let first = extract_frame(&mut buffer).expect("first");
        assert!(first.checksum_ok);
        let second = extract_frame(&mut buffer).expect("second");
        assert!(second.checksum_ok);
    }
}
