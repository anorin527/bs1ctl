//! 温度传感器：CPU 走 Windows 性能计数器（ACPI 热区），GPU 走 NVIDIA NVML。
//!
//! - CPU：`\Thermal Zone Information(*)\High Precision Temperature`（0.1 K）或
//!   `\Thermal Zone Information(*)\Temperature`（K），取所有热区实例的最大值。
//!   该计数器普通用户可读，无需驱动或管理员权限（实测 Win11 26100 可用）。
//! - GPU：`nvml.dll`（NVIDIA 驱动自带，System32 下），`nvmlDeviceGetTemperature`。
//!   非 NVIDIA 机器上初始化失败时自动降级为 None。
//!
//! 两个来源都不可用时，智能控制会报告"温度传感器不可用"并停用。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, FARPROC, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PdhRemoveCounter, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER,
    PDH_HQUERY, PDH_MORE_DATA,
};

/// 两次重试温度源初始化的最小间隔（启动时驱动可能还没就绪）。
const SENSOR_RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TempReading {
    /// CPU / ACPI 热区温度（摄氏度）。
    pub cpu_c: Option<f32>,
    /// GPU 温度（摄氏度），无 NVIDIA 显卡时为 None。
    pub gpu_c: Option<f32>,
}

impl TempReading {
    /// 智能控制使用的有效温度：可用来源里取最大者。
    pub fn effective(&self) -> Option<f32> {
        match (self.cpu_c, self.gpu_c) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// 性能计数器形式的 ACPI 热区温度读取器。
struct ThermalZoneCounter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    /// true = High Precision Temperature（0.1 K 分辨率）；false = Temperature（K）。
    high_precision: bool,
}

impl ThermalZoneCounter {
    fn open(path: PCWSTR, high_precision: bool) -> Option<Self> {
        // SAFETY: 全部为 PDH 查询对象；成功返回才构造 Self，Drop 中成对释放。
        unsafe {
            let mut query = PDH_HQUERY::default();
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 || query.is_invalid() {
                return None;
            }
            let mut counter = PDH_HCOUNTER::default();
            let status = PdhAddEnglishCounterW(query, path, 0, &mut counter);
            if status != 0 || counter.is_invalid() {
                let _ = PdhCloseQuery(query);
                return None;
            }
            // 第一次 collect 建立基线，之后的采样才有值。
            let _ = PdhCollectQueryData(query);
            Some(ThermalZoneCounter {
                query,
                counter,
                high_precision,
            })
        }
    }

    fn new() -> Option<Self> {
        Self::open(
            w!(r"\Thermal Zone Information(*)\High Precision Temperature"),
            true,
        )
        .or_else(|| Self::open(w!(r"\Thermal Zone Information(*)\Temperature"), false))
    }

    /// 采样一次，返回摄氏度（所有热区实例的最大值）。
    fn sample(&mut self) -> Option<f32> {
        // SAFETY: query/counter 由 Self 持有且有效；缓冲区大小由 API 先行返回。
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let mut size: u32 = 0;
            let mut count: u32 = 0;
            let probe = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                None,
            );
            if probe != PDH_MORE_DATA || size == 0 {
                return None;
            }
            let item_size = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let capacity = (size as usize / item_size) + 2;
            let mut buffer: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> =
                vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity];
            let mut size2 = (capacity * item_size) as u32;
            let mut count2: u32 = 0;
            let status = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size2,
                &mut count2,
                Some(buffer.as_mut_ptr()),
            );
            if status != 0 {
                return None;
            }
            let mut best: Option<f32> = None;
            for item in buffer.iter().take(count2 as usize) {
                let value = item.FmtValue.Anonymous.doubleValue;
                if !(value.is_finite() && value > 0.0) {
                    continue;
                }
                let celsius = (if self.high_precision {
                    value / 10.0 - 273.15
                } else {
                    value - 273.15
                }) as f32;
                if !(0.0..=125.0).contains(&celsius) {
                    continue;
                }
                best = Some(best.map_or(celsius, |b: f32| b.max(celsius)));
            }
            best
        }
    }
}

impl Drop for ThermalZoneCounter {
    fn drop(&mut self) {
        // SAFETY: 句柄由 Self 独占，Drop 只执行一次。
        unsafe {
            let _ = PdhRemoveCounter(self.counter);
            let _ = PdhCloseQuery(self.query);
        }
    }
}

type NvmlInitFn = unsafe extern "system" fn() -> i32;
type NvmlShutdownFn = unsafe extern "system" fn() -> i32;
type NvmlGetHandleFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;
type NvmlGetTemperatureFn = unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32;

/// NVIDIA NVML 最薄的一层封装（只用于读 GPU 温度）。
struct Nvml {
    module: HMODULE,
    device: *mut c_void,
    shutdown: NvmlShutdownFn,
    get_temperature: NvmlGetTemperatureFn,
}

// SAFETY: NVML 句柄只在设备线程里使用；裸指针不跨线程共享（Sensors 整体由 Mutex 保护）。
unsafe impl Send for Nvml {}

impl Nvml {
    fn new() -> Option<Self> {
        // SAFETY: 动态加载驱动自带 DLL；失败一律降级返回 None。
        unsafe {
            let module = LoadLibraryW(w!("nvml.dll")).ok()?;
            let Some(init_ptr) = GetProcAddress(module, PCSTR(b"nvmlInit_v2\0".as_ptr())) else {
                let _ = FreeLibrary(module);
                return None;
            };
            let Some(handle_ptr) =
                GetProcAddress(module, PCSTR(b"nvmlDeviceGetHandleByIndex_v2\0".as_ptr()))
            else {
                let _ = FreeLibrary(module);
                return None;
            };
            let Some(temp_ptr) =
                GetProcAddress(module, PCSTR(b"nvmlDeviceGetTemperature\0".as_ptr()))
            else {
                let _ = FreeLibrary(module);
                return None;
            };
            let Some(shutdown_ptr) = GetProcAddress(module, PCSTR(b"nvmlShutdown\0".as_ptr()))
            else {
                let _ = FreeLibrary(module);
                return None;
            };

            let init: NvmlInitFn = std::mem::transmute(init_ptr);
            let get_handle: NvmlGetHandleFn = std::mem::transmute(handle_ptr);
            let get_temperature: NvmlGetTemperatureFn = std::mem::transmute(temp_ptr);
            let shutdown: NvmlShutdownFn = std::mem::transmute(shutdown_ptr);

            if init() != 0 {
                let _ = FreeLibrary(module);
                return None;
            }
            let mut device: *mut c_void = std::ptr::null_mut();
            if get_handle(0, &mut device) != 0 || device.is_null() {
                let _ = shutdown();
                let _ = FreeLibrary(module);
                return None;
            }
            Some(Nvml {
                module,
                device,
                shutdown,
                get_temperature,
            })
        }
    }

    fn sample(&self) -> Option<f32> {
        // SAFETY: device 在本结构体存活期间有效（NVML 文档保证）。
        unsafe {
            let mut value: u32 = 0;
            // sensor 0 = NVML_TEMPERATURE_GPU
            if (self.get_temperature)(self.device, 0, &mut value) == 0 && value <= 125 {
                Some(value as f32)
            } else {
                None
            }
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: 与 new 中的 init 成对。
        unsafe {
            let _ = (self.shutdown)();
            let _ = FreeLibrary(self.module);
        }
    }
}

/// 温度传感器集合：持有已初始化的读取器，周期性采样。
pub struct Sensors {
    thermal: Option<ThermalZoneCounter>,
    nvml: Option<Nvml>,
    last_init_attempt: Instant,
    last_reading: TempReading,
}

impl Sensors {
    pub fn new() -> Self {
        let thermal = ThermalZoneCounter::new();
        let nvml = Nvml::new();
        Sensors {
            thermal,
            nvml,
            last_init_attempt: Instant::now(),
            last_reading: TempReading::default(),
        }
    }

    /// 采样一次；某个来源不存在时会隔 60 秒重试初始化（例如驱动延迟启动）。
    pub fn poll(&mut self) -> TempReading {
        if self.thermal.is_none() || self.nvml.is_none() {
            if self.last_init_attempt.elapsed() >= SENSOR_RETRY {
                self.last_init_attempt = Instant::now();
                if self.thermal.is_none() {
                    self.thermal = ThermalZoneCounter::new();
                }
                if self.nvml.is_none() {
                    self.nvml = Nvml::new();
                }
            }
        }
        let cpu_c = self.thermal.as_mut().and_then(|t| t.sample());
        let gpu_c = self.nvml.as_ref().and_then(|n| n.sample());
        self.last_reading = TempReading { cpu_c, gpu_c };
        self.last_reading
    }

    pub fn last(&self) -> TempReading {
        self.last_reading
    }

    /// 当前是否有可用温度来源。
    pub fn available(&self) -> bool {
        self.thermal.is_some() || self.nvml.is_some()
    }
}

impl Default for Sensors {
    fn default() -> Self {
        Self::new()
    }
}

/// 供 CLI 使用的温度采样辅助：打印若干次原始读数。
pub fn sample_loop(interval: Duration, samples: u32) -> i32 {
    let mut sensors = Sensors::new();
    if !sensors.available() {
        println!("温度传感器不可用：ACPI 热区与 NVML 都初始化失败");
        return 1;
    }
    for i in 0..samples {
        let t = sensors.poll();
        println!(
            "[{}/{}] CPU={} GPU={} 有效={}",
            i + 1,
            samples,
            fmt_temp(t.cpu_c),
            fmt_temp(t.gpu_c),
            fmt_temp(t.effective())
        );
        if i + 1 < samples {
            std::thread::sleep(interval);
        }
    }
    0
}

pub fn fmt_temp(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{v:.1}°C"),
        None => "--".to_string(),
    }
}

/// 无用变量抑制：FARPROC 仅出现在类型转换路径上。
#[allow(dead_code)]
fn _assert_farproc_size(_: FARPROC) {}
