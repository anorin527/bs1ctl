//! USB HID 传输：通过 SetupAPI 枚举并打开 Flydigi BS1 的厂商自定义 HID 集合。
//!
//! 报告布局遵循项目协议模块的约定：
//! - 写：缓冲区 [0] 为 HID 输出报告 ID（[`protocol::HID_OUTPUT_REPORT_ID`]，0x01），
//!   之后是 31 字节帧数据（[`protocol::wrap_hid_report`] 生成）；
//! - 读：Windows 总会在 ReadFile 缓冲区前部填入报告 ID 字节，因此帧不一定从下标 0
//!   开始。这里不依赖固定偏移，而是在原始缓冲中扫描帧魔数 `0x5A 0xA5`，
//!   再把从魔数开始的切片交给 [`protocol::parse_frame`]（它会校验长度与校验和）。
//!
//! 生命周期：
//! - 写路径在调用线程内用重叠 I/O 完成，短超时保护设备挂起；
//! - 读路径由独立线程做重叠 ReadFile，把解析出的 [`protocol::Frame`] 送入
//!   `std::sync::mpsc` 通道；
//! - [`HidTransport::close`] 先置停止标志、再 `CancelIoEx`、最后 join 读线程并关闭
//!   句柄。join 保证线程退出时没有任何指向线程栈 `OVERLAPPED` 的 IRP 仍在飞行。

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{HRESULT, HSTRING, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_GetProductString, HidP_GetCaps, HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS,
    PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE, HANDLE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use crate::protocol::{self, Frame};
use crate::state::ConnKind;
use crate::transport::{ReadResult, Transport};

/// 主标识：Go 参考实现抓到的 BS1 USB HID 设备。
const FLYDIGI_VID_PRIMARY: u16 = 0x04A0;
const FLYDIGI_PID_PRIMARY: u16 = 0x2501;
/// 官方 App 报告里的 BS2 系列 VID（HidSharp 按产品名枚举），BS1 产品名也可能落在该 VID 下。
const FLYDIGI_VID_ALT: u16 = 0x37D7;
/// 产品名匹配子串（小写比较）。
const BS1_NAME_MARKER: &str = "flydigi bs1";
/// 厂商自定义 HID 集合的 Usage Page 下限（HID 规范中 0xFF00-0xFFFF 为厂商自定义）。
const VENDOR_USAGE_PAGE_MIN: u16 = 0xFF00;

/// 设备静默阈值：正常时设备约 2Hz 推送 0xEF 状态帧（风扇停转时也一样），
/// 超过该时间一个帧都没收到，说明链路静默（USB 休眠/被系统挂起），需要重连。
const STALE_TIMEOUT: Duration = Duration::from_secs(20);
/// 读线程等待单次重叠读完成的轮询间隔：数据到达会立刻唤醒，这里只用于周期性检查停止标志。
const READ_POLL_INTERVAL_MS: u32 = 200;
/// 一次 32 字节 HID 报告写入不应超过该时间；超时视为设备挂起。
const WRITE_TIMEOUT_MS: u32 = 2000;
/// 产品字符串缓冲容量（UTF-16 码元数）。
const PRODUCT_STRING_CAPACITY: usize = 128;

/// 打开 USB 连接的 Flydigi BS1 HID 设备，返回传输实现。
///
/// 失败时返回中文错误描述（未找到设备 / 打开失败 / 启动读取线程失败），
/// 由上层记录并稍后重试。
pub fn connect() -> Result<Box<dyn crate::transport::Transport>, String> {
    let found = find_device()?;
    let label = device_label(&found);
    let input_report_len = found.input_report_len as usize;
    let output_report_len = found.output_report_len as usize;
    let handle = found.handle;

    let read_event = create_event(true)?;
    let write_event = create_event(true)?;

    let stop = Arc::new(AtomicBool::new(false));
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();

    let reader = {
        let stop = Arc::clone(&stop);
        // 读线程只使用裸句柄与事件值：它们的真正所有权仍在 HidTransport 中，
        // 且 close() 会先 join 本线程再释放，因此线程存活期间句柄一定有效。
        let device = SendHandle(handle.get());
        let read_done = SendHandle(read_event.get());
        thread::Builder::new()
            .name("bs1-hid-reader".to_string())
            .spawn(move || reader_loop(device, read_done, stop, frames_tx, input_report_len))
            .map_err(|error| format!("启动 HID 读取线程失败: {error}"))?
    };

    Ok(Box::new(HidTransport {
        handle: Some(handle),
        write_event: Some(write_event),
        stop,
        frames: frames_rx,
        last_rx: Instant::now(),
        reader: Some(reader),
        label,
        output_report_len,
    }))
}

/// `Transport` 的 HID 实现。
struct HidTransport {
    /// 设备句柄；`close()` 之后为 `None`。
    handle: Option<OwnedHandle>,
    /// 写路径使用的重叠事件（手动重置）；`close()` 之后为 `None`。
    write_event: Option<OwnedHandle>,
    /// 通知读线程退出。
    stop: Arc<AtomicBool>,
    /// 读线程解析出的帧。
    frames: Receiver<Frame>,
    /// 最近一次收到帧的时刻，用于 USB 静默检测。
    last_rx: Instant,
    /// 读线程句柄；join 后置空，避免重复 join。
    reader: Option<JoinHandle<()>>,
    /// 设备标签，构造时确定。
    label: String,
    /// 输出报告总长度（含报告 ID 字节）。
    output_report_len: usize,
}

impl Transport for HidTransport {
    fn kind(&self) -> ConnKind {
        ConnKind::Hid
    }

    fn device_label(&self) -> String {
        self.label.clone()
    }

    fn read_frame(&mut self, timeout: Duration) -> ReadResult {
        match self.frames.recv_timeout(timeout) {
            Ok(frame) => {
                self.last_rx = Instant::now();
                ReadResult::Frame(frame)
            }
            Err(RecvTimeoutError::Timeout) => {
                // 设备静默过久：USB 休眠/重新插拔后设备仍枚举在总线上但不再推帧，
                // 返回 Closed 让工作线程关闭句柄并重连。
                if self.last_rx.elapsed() > STALE_TIMEOUT {
                    ReadResult::Closed
                } else {
                    ReadResult::Timeout
                }
            }
            // 读线程已退出（读错误 / 句柄失效），通道断开即链路关闭。
            Err(RecvTimeoutError::Disconnected) => ReadResult::Closed,
        }
    }

    fn write_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        let Some(handle) = self.handle.as_ref().map(OwnedHandle::get) else {
            return Err("HID 设备已关闭".to_string());
        };
        let Some(report) = protocol::wrap_hid_report(frame) else {
            return Err(format!("HID 输出帧长度非法（{} 字节）", frame.len()));
        };
        if self.output_report_len < report.len() {
            return Err(format!("HID 输出报告长度异常: {}", self.output_report_len));
        }
        let mut buffer = vec![0u8; self.output_report_len];
        buffer[..report.len()].copy_from_slice(&report);

        let Some(event) = self.write_event.as_ref().map(OwnedHandle::get) else {
            return Err("HID 设备已关闭".to_string());
        };
        // SAFETY: event 为传输对象持有的有效匿名手动重置事件；上一笔写已完成才会走到这里。
        let _ = unsafe { ResetEvent(event) };

        let mut overlapped = OVERLAPPED::default();
        overlapped.hEvent = event;
        let mut written: u32 = 0;
        // SAFETY: handle 以 FILE_FLAG_OVERLAPPED 打开且在本调用期间保持有效；
        // buffer 与 overlapped 都在本栈帧中存活到操作完成（或取消并等待完成）。
        let result = unsafe {
            WriteFile(
                handle,
                Some(&buffer[..]),
                Some(&mut written as *mut u32),
                Some(&mut overlapped),
            )
        };

        match result {
            Ok(()) => {
                if written as usize != self.output_report_len {
                    return Err(format!(
                        "HID 报告写入不完整: {written}/{}",
                        self.output_report_len
                    ));
                }
            }
            Err(error) if error.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                // SAFETY: 事件属于本句柄的重叠写操作。
                let wait = unsafe { WaitForSingleObject(event, WRITE_TIMEOUT_MS) };
                if wait != WAIT_OBJECT_0 {
                    // 超时/失败：取消并等待 IRP 真正结束，否则内核可能在本函数返回后
                    // 继续写栈上的 OVERLAPPED。
                    cancel_pending_io(handle, &overlapped);
                    return Err("写入 HID 设备超时".to_string());
                }
                let mut transferred: u32 = 0;
                // SAFETY: 事件已通知，说明重叠操作已结束；overlapped 仍在本栈帧内。
                let io = unsafe {
                    GetOverlappedResult(
                        handle,
                        &overlapped,
                        &mut transferred as *mut u32,
                        false,
                    )
                };
                if let Err(io_error) = io {
                    return Err(format!("写入 HID 设备失败: {}", io_error.message()));
                }
                if transferred as usize != self.output_report_len {
                    return Err(format!(
                        "HID 报告写入不完整: {transferred}/{}",
                        self.output_report_len
                    ));
                }
            }
            Err(error) => {
                return Err(format!("写入 HID 设备失败: {}", error.message()));
            }
        }
        Ok(())
    }

    fn close(&mut self) {
        // 幂等：重复调用时各字段均已为 None，只剩 join 之后的空操作。
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.as_ref() {
            // SAFETY: 取消该句柄上所有挂起的重叠 I/O（读取线程的 ReadFile）；
            // 句柄在 join 完成前不会被关闭。
            let _ = unsafe { CancelIoEx(handle.get(), None) };
        }
        if let Some(reader) = self.reader.take() {
            // join 让读线程在退出前完成取消收尾，保证没有 IRP 引用线程栈数据。
            let _ = reader.join();
        }
        self.write_event.take();
        self.handle.take();
    }
}

impl Drop for HidTransport {
    fn drop(&mut self) {
        // device.rs 会显式调用 close()；这里兜底，避免异常路径泄漏读线程与句柄。
        self.close();
    }
}

/// 持有 Win32 句柄的 RAII 包装：离开作用域时关闭，只关闭一次。
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    fn get(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄归本包装所有，且此处是唯一关闭点；关闭失败不影响内存安全。
            let _ = unsafe { CloseHandle(self.0) };
            self.0 = HANDLE::default();
        }
    }
}

// SAFETY: Win32 句柄是内核对象的不透明引用，可以跨线程使用；其关闭由 OwnedHandle
// 在所有权结束时执行一次，因此把句柄值交给读取线程是安全的。
unsafe impl Send for OwnedHandle {}

/// 可发送的裸 `HANDLE` 副本（不拥有所有权），仅供读线程内部使用。
#[derive(Clone, Copy)]
struct SendHandle(HANDLE);

// SAFETY: 同 `OwnedHandle`：句柄可跨线程使用，这里不承担关闭职责。
unsafe impl Send for SendHandle {}

/// SetupAPI 设备信息集的 RAII 包装。
struct DeviceInfoSet(HDEVINFO);

impl DeviceInfoSet {
    fn get(&self) -> HDEVINFO {
        self.0
    }
}

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 设备信息集归本包装所有，只销毁一次。
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

/// 已打开并通过匹配的 HID 设备。
struct FoundDevice {
    handle: OwnedHandle,
    vid: u16,
    pid: u16,
    product: String,
    /// 输入报告总长度（含报告 ID 字节），来自 HID 描述符。
    input_report_len: u16,
    /// 输出报告总长度（含报告 ID 字节），来自 HID 描述符。
    output_report_len: u16,
    /// 匹配优先级：数值越大越优先。
    score: u32,
}

/// 枚举所有 HID 设备接口，返回匹配度最高的 Flydigi BS1。
fn find_device() -> Result<FoundDevice, String> {
    // SAFETY: HidD_GetHidGuid 只填写返回值，不涉及外部指针。
    let hid_guid = unsafe { HidD_GetHidGuid() };

    // SAFETY: 参数均为有效常量/空指针；返回的设备信息集由 DeviceInfoSet 负责销毁。
    let device_info_set = unsafe {
        SetupDiGetClassDevsW(
            Some(&hid_guid as *const windows::core::GUID),
            None::<&PCWSTR>,
            None,
            DIGCF_DEVICEINTERFACE | DIGCF_PRESENT,
        )
    }
    .map_err(|error| format!("枚举 HID 设备失败: {}", error.message()))?;
    let device_info_set = DeviceInfoSet(device_info_set);

    let mut best: Option<FoundDevice> = None;
    let mut index: u32 = 0;
    loop {
        let mut interface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: 设备信息集有效；interface_data 是大小正确的输出结构，其余可选参数为空。
        match unsafe {
            SetupDiEnumDeviceInterfaces(
                device_info_set.get(),
                None,
                &hid_guid,
                index,
                &mut interface_data,
            )
        } {
            Ok(()) => {}
            Err(error) if error.code() == HRESULT::from_win32(ERROR_NO_MORE_ITEMS.0) => break,
            Err(error) => return Err(format!("枚举 HID 设备接口失败: {}", error.message())),
        }
        index += 1;

        if let Some(candidate) = open_candidate(device_info_set.get(), &interface_data) {
            let better = best
                .as_ref()
                .is_none_or(|current| candidate.score > current.score);
            if better {
                best = Some(candidate);
            }
        }
    }

    best.ok_or_else(|| {
        format!(
            "未找到 USB 连接的 Flydigi BS1（VID {FLYDIGI_VID_PRIMARY:04X} / PID {FLYDIGI_PID_PRIMARY:04X}）"
        )
    })
}

/// 尝试打开单个 HID 集合：读取 VID/PID、产品名与报告长度，匹配失败则关闭并返回 None。
fn open_candidate(
    device_info_set: HDEVINFO,
    interface_data: &SP_DEVICE_INTERFACE_DATA,
) -> Option<FoundDevice> {
    let path = interface_device_path(device_info_set, interface_data)?;
    let path = HSTRING::from_wide(&path);

    // SAFETY: path 是有效的、以 NUL 结尾的 UTF-16 设备接口路径；
    // 所有句柄在失败时由 OwnedHandle 关闭。句柄以重叠 I/O 方式打开。
    let handle = unsafe {
        CreateFileW(
            &path,
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .ok()?;
    let handle = OwnedHandle::new(handle);

    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    // SAFETY: handle 有效，attributes 已设置 Size。
    if !unsafe { HidD_GetAttributes(handle.get(), &mut attributes) } {
        return None;
    }
    let vid = attributes.VendorID;
    let pid = attributes.ProductID;

    // 产品名用于匹配与显示；读取失败时退化为空串，仍可凭 VID/PID 匹配。
    let product = read_product_string(handle.get()).unwrap_or_default();

    let mut preparsed: PHIDP_PREPARSED_DATA = Default::default();
    // SAFETY: handle 有效；preparsed 为输出参数。
    if !unsafe { HidD_GetPreparsedData(handle.get(), &mut preparsed) } {
        return None;
    }
    let mut caps = HIDP_CAPS::default();
    // SAFETY: preparsed 由 HidD_GetPreparsedData 分配；caps 为输出结构。
    let caps_status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
    // SAFETY: 用完必须归还 HidD_GetPreparsedData 分配的内存。
    let _ = unsafe { HidD_FreePreparsedData(preparsed) };
    if caps_status != HIDP_STATUS_SUCCESS {
        return None;
    }

    let vendor_collection = caps.UsagePage >= VENDOR_USAGE_PAGE_MIN;
    let name_lower = product.to_lowercase();
    let name_match = name_lower.contains(BS1_NAME_MARKER);
    let main_pair = vid == FLYDIGI_VID_PRIMARY && pid == FLYDIGI_PID_PRIMARY;
    // 官方 App 按产品名枚举（HidSharp），其报告中的 VID 与 Go 参考实现不同，
    // 因此 ALT VID 下只要产品名含 BS1 也接受。
    let alt_pair_named = vid == FLYDIGI_VID_ALT && name_lower.contains("bs1");
    if !(name_match || (main_pair && vendor_collection) || alt_pair_named) {
        return None;
    }

    // 报告长度以描述符为准，不硬编码；描述符异常（0）时退回协议约定的 32 字节报告。
    let fallback = protocol::HID_REPORT_LEN as u16;
    let input_report_len = if caps.InputReportByteLength == 0 {
        fallback
    } else {
        caps.InputReportByteLength
    };
    let output_report_len = if caps.OutputReportByteLength == 0 {
        fallback
    } else {
        caps.OutputReportByteLength
    };

    // 同一设备可能暴露多个集合（如键盘/鼠标/厂商集合），优先既能收状态又能发命令的
    // 双向集合（BS1 厂商集合的输入/输出报告长度均为 32），其次才是厂商自定义集合。
    let mut score = 0u32;
    if caps.InputReportByteLength > 0 && caps.OutputReportByteLength > 0 {
        score += 8;
    }
    if vendor_collection {
        score += 4;
    }
    if name_match {
        score += 2;
    }
    if main_pair {
        score += 1;
    }

    Some(FoundDevice {
        handle,
        vid,
        pid,
        product,
        input_report_len,
        output_report_len,
        score,
    })
}

/// 两次调用 SetupDiGetDeviceInterfaceDetailW：先取所需字节数，再取设备接口路径。
///
/// 返回路径的 UTF-16 码元（不含结尾 NUL）。
fn interface_device_path(
    device_info_set: HDEVINFO,
    interface_data: &SP_DEVICE_INTERFACE_DATA,
) -> Option<Vec<u16>> {
    let mut required: u32 = 0;
    // 第一次调用只查询所需缓冲区大小；此时按文档会以 ERROR_INSUFFICIENT_BUFFER 失败，
    // 我们只需要 Out 参数，所以忽略返回值。
    // SAFETY: device_info_set 与 interface_data 均有效；detail 为 None 时不写缓冲区。
    let _ = unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            device_info_set,
            interface_data,
            None,
            0,
            Some(&mut required as *mut u32),
            None,
        )
    };
    if required == 0 {
        return None;
    }

    // detail 结构尾部是可变的 UTF-16 路径；用 u64 分配保证 8 字节对齐（结构体仅要求 4 字节）。
    let words = (required as usize).div_ceil(size_of::<u64>());
    let mut storage = vec![0u64; words];
    let detail = storage.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
    // SAFETY: storage 至少提供 required 字节；cbSize 必须是本结构体在 x64 上的实际大小
    // （8，= 4 字节 cbSize + 4 字节起始的 DevicePath），而不是某些旧文档里的字面量 6。
    unsafe {
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
    }
    // SAFETY: 同上；required 为缓冲区字节数，成功时写入完整设备路径。
    unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            device_info_set,
            interface_data,
            Some(detail),
            required,
            None,
            None,
        )
    }
    .ok()?;

    let path_offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    // SAFETY: storage 覆盖 required 字节；路径起点 = 结构体起始 + DevicePath 字段偏移。
    let path_ptr = unsafe { (detail as *const u8).add(path_offset) as *const u16 };
    // 设备接口路径远小于该上限（4096 个 UTF-16 码元）；上限用于防御异常数据。
    const MAX_PATH_WORDS: usize = 4096;
    let mut path_len = 0usize;
    // SAFETY: 从 path_ptr 起逐码元读取，最多 MAX_PATH_WORDS 个，均在 required 字节缓冲区内。
    while path_len < MAX_PATH_WORDS && unsafe { *path_ptr.add(path_len) } != 0 {
        path_len += 1;
    }
    if path_len == 0 || path_len >= MAX_PATH_WORDS {
        return None;
    }
    // SAFETY: 前 path_len 个 u16 已在缓冲区内初始化。
    Some(unsafe { std::slice::from_raw_parts(path_ptr, path_len) }.to_vec())
}

/// 读取 HID 产品字符串（HidD_GetProductString 输出 UTF-16、NUL 结尾）。
fn read_product_string(handle: HANDLE) -> Option<String> {
    let mut buffer = vec![0u16; PRODUCT_STRING_CAPACITY];
    // SAFETY: handle 有效；buffer 容量以字节数传入，函数最多写入该字节数。
    let ok = unsafe {
        HidD_GetProductString(
            handle,
            buffer.as_mut_ptr() as *mut c_void,
            (buffer.len() * size_of::<u16>()) as u32,
        )
    };
    if !ok {
        return None;
    }
    let len = buffer.iter().position(|&word| word == 0)?;
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// 创建匿名手动重置事件，用于重叠 I/O 完成通知。
fn create_event(manual_reset: bool) -> Result<OwnedHandle, String> {
    // SAFETY: 无外部指针，参数均为标量；返回句柄归 OwnedHandle 所有。
    let handle = unsafe { CreateEventW(None, manual_reset, false, None::<&PCWSTR>) }
        .map_err(|error| format!("创建 HID 事件对象失败: {}", error.message()))?;
    Ok(OwnedHandle::new(handle))
}

/// 生成设备标签，例如 `Flydigi BS1 (USB 04A0:2501)`。
fn device_label(found: &FoundDevice) -> String {
    let product = found.product.trim();
    let identity = format!("{:04X}:{:04X}", found.vid, found.pid);
    if product.is_empty() || product.to_lowercase().contains(BS1_NAME_MARKER) {
        format!("Flydigi BS1 (USB {identity})")
    } else {
        format!("Flydigi BS1 (USB {identity}, {product})")
    }
}

/// 读取线程主体：循环重叠 ReadFile，解析出完整帧后送入通道。
///
/// 整个循环内不允许带着挂起的 IRP 返回：`OVERLAPPED` 与读缓冲区都在本线程栈/堆帧上，
/// 若线程先退出而 I/O 未完成，内核会写入已失效的内存。
fn reader_loop(
    device: SendHandle,
    read_event: SendHandle,
    stop: Arc<AtomicBool>,
    frames_tx: Sender<Frame>,
    buffer_len: usize,
) {
    let handle = device.0;
    let event = read_event.0;
    if buffer_len == 0 {
        // 异常报告长度：直接结束，让 read_frame 通过通道断开看到 Closed。
        return;
    }
    let mut buffer = vec![0u8; buffer_len];

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: event 是 HidTransport 持有的有效事件，关闭发生在本线程 join 之后；
        // 上一笔读已完成，重置事件供本次使用。
        if unsafe { ResetEvent(event) }.is_err() {
            return;
        }

        let mut overlapped = OVERLAPPED::default();
        overlapped.hEvent = event;
        let mut transferred: u32 = 0;
        // SAFETY: handle 在读取线程存活期间保持有效（close() 先 join 再关闭）；
        // buffer 与 overlapped 在本栈帧存活到 I/O 完成或被取消并等待结束。
        let read = unsafe {
            ReadFile(
                handle,
                Some(&mut buffer[..]),
                Some(&mut transferred as *mut u32),
                Some(&mut overlapped),
            )
        };

        match read {
            Ok(()) => {}
            Err(error) if error.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                if !wait_for_read(event, &stop) {
                    // 收到停止信号：取消挂起的读并等待 IRP 结束，之后才能安全返回。
                    cancel_pending_io(handle, &overlapped);
                    return;
                }
            }
            // 读错误（设备拔出/句柄失效）：退出线程，通道断开即通知上层 Closed。
            Err(_) => return,
        }

        // SAFETY: 上面的读操作已完成（同步完成或事件已通知）；overlapped 仍在本栈帧内。
        let io = unsafe {
            GetOverlappedResult(handle, &overlapped, &mut transferred as *mut u32, false)
        };
        if io.is_err() {
            return;
        }
        if transferred == 0 {
            continue;
        }
        let len = (transferred as usize).min(buffer.len());
        if !emit_frames(&buffer[..len], &frames_tx) {
            // 上层已丢弃接收端：结束线程。
            return;
        }
    }
}

/// 等待读事件；超时则周期检查停止标志，返回 false 表示应停止读取。
fn wait_for_read(event: HANDLE, stop: &AtomicBool) -> bool {
    loop {
        // SAFETY: event 有效。
        let wait = unsafe { WaitForSingleObject(event, READ_POLL_INTERVAL_MS) };
        if wait == WAIT_OBJECT_0 {
            return true;
        }
        if wait != WAIT_TIMEOUT {
            return false;
        }
        if stop.load(Ordering::SeqCst) {
            return false;
        }
    }
}

/// 取消一个挂起的重叠 I/O 并等待其真正结束，确保调用方的 `OVERLAPPED` 不再被内核引用。
fn cancel_pending_io(handle: HANDLE, overlapped: &OVERLAPPED) {
    // SAFETY: overlapped 指向调用方栈帧中刚发起且尚未完成的 IRP；取消只影响该操作。
    unsafe {
        let _ = CancelIoEx(handle, Some(overlapped as *const OVERLAPPED));
    }
    let mut transferred: u32 = 0;
    // bWait=true：等待取消完成。取消后通常返回 ERROR_OPERATION_ABORTED，属预期结果。
    // SAFETY: 同上；等待期间 overlapped 保持有效。
    let _ = unsafe {
        GetOverlappedResult(handle, overlapped, &mut transferred as *mut u32, true)
    };
}

/// 在原始输入缓冲中定位帧起点（魔数 `0x5A 0xA5`），解析成功则送入通道。
///
/// Windows 会在缓冲区前部填报告 ID，不同固件还可能带额外前缀（官方 App 同样采用
/// 扫描方式而不是固定偏移），所以这里不能假设从下标 0 开始。
/// 返回 false 表示通道已断开，线程应退出。
fn emit_frames(buffer: &[u8], frames_tx: &Sender<Frame>) -> bool {
    let Some(start) = buffer
        .windows(2)
        .position(|pair| pair[0] == protocol::MAGIC0 && pair[1] == protocol::MAGIC1)
    else {
        return true;
    };
    match protocol::parse_frame(&buffer[start..]) {
        Some(frame) => frames_tx.send(frame).is_ok(),
        None => true,
    }
}
