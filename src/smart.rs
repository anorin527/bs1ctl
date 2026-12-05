//! 智能转速控制：与官方 FlydigiSpaceStation 相同的实现方式。
//!
//! 官方做法（`analysis\out\smart-mode-research.md`）：
//! - 温度取 CPU/GPU 中更热的那个，用 floor 查表（无插值、无平滑）；
//! - 每 500ms 计算一次目标转速，仅当目标与设备 0xEF 上报的目标不同时才发 0x21；
//! - 进入智能时强制 0x46 开灯 + 按温度档位发 0x44 智能灯效，退出时 0x24 + 0x44 00 + 恢复灯开关；
//! - BS1 原厂曲线（5v）：30/40→1300，50→1700，60→2100，70→2400，80~100→2700。

use std::time::Duration;

/// 官方 BS1 5v 曲线（30、40℃ 恒 1300，80℃ 起封顶 2700）。
pub const DEFAULT_CURVE: &[(f32, u16)] = &[
    (30.0, 1300),
    (40.0, 1300),
    (50.0, 1700),
    (60.0, 2100),
    (70.0, 2400),
    (80.0, 2700),
    (90.0, 2700),
    (100.0, 2700),
];

/// BS1 5v 曲线下限（官方 JSON minRPM=1000，曲线最低点 1300）。
pub const DEFAULT_MIN_RPM: u16 = 1000;
/// BS1 5v 曲线上限（官方 JSON maxRPM=2700；9v/20v 为 3000）。
pub const DEFAULT_MAX_RPM: u16 = 2700;

/// 官方采样/下发周期：配置页打开时 500ms。
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// 智能灯效换档的额外回差（比官方多 1.5℃，避免温度在阈值附近抖动导致灯效频繁切换）。
pub const LIGHT_HYSTERESIS: f32 = 1.5;

/// 灯效档位的温度阈值表：CPU（60/85/90）与 GPU（60/76/80）。
const CPU_LIGHT_TABLE: [f32; 3] = [60.0, 85.0, 90.0];
const GPU_LIGHT_TABLE: [f32; 3] = [60.0, 76.0, 80.0];

#[derive(Debug, Clone)]
pub struct SmartConfig {
    pub enabled: bool,
    pub curve: Vec<(f32, u16)>,
    pub min_rpm: u16,
    pub max_rpm: u16,
}

impl Default for SmartConfig {
    fn default() -> Self {
        SmartConfig {
            enabled: false,
            curve: DEFAULT_CURVE.to_vec(),
            min_rpm: DEFAULT_MIN_RPM,
            max_rpm: DEFAULT_MAX_RPM,
        }
    }
}

impl SmartConfig {
    /// 从配置字符串解析曲线（`30:1300,60:2100`）；至少 2 个点才算有效。
    pub fn parse_curve(text: &str) -> Option<Vec<(f32, u16)>> {
        let mut points: Vec<(f32, u16)> = Vec::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (temp, rpm) = part.split_once(':')?;
            let temp: f32 = temp.trim().parse().ok()?;
            let rpm: u16 = rpm.trim().parse().ok()?;
            if !(0.0..=150.0).contains(&temp) || !(200..=5000).contains(&rpm) {
                return None;
            }
            points.push((temp, rpm));
        }
        points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        points.dedup_by(|a, b| (a.0 - b.0).abs() < f32::EPSILON);
        if points.len() < 2 {
            return None;
        }
        Some(points)
    }

    pub fn curve_to_string(curve: &[(f32, u16)]) -> String {
        curve
            .iter()
            .map(|(t, r)| format!("{t:.0}:{r}"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// 官方 `FuzzyDict.Find`：floor 查表——取「≤ 当前温度的最大温度点」的 RPM。
/// 低于首点取首值，高于末点取末值。
pub fn lookup_floor(curve: &[(f32, u16)], temp_c: f32) -> u16 {
    if curve.is_empty() {
        return DEFAULT_MIN_RPM;
    }
    if temp_c <= curve[0].0 {
        return curve[0].1;
    }
    let mut rpm = curve[0].1;
    for &(t, r) in curve {
        if temp_c >= t {
            rpm = r;
        } else {
            break;
        }
    }
    rpm
}

/// 官方智能灯效档位：取 CPU/GPU 更热的那个，用各自的阈值表做 floor 查表。
///
/// 返回 1..=4（1 最低温档，4 最高温档）；`prev` 用于 1.5℃ 回差（0 表示首次进入）。
pub fn light_mode(cpu_c: f32, gpu_c: f32, prev: u8) -> u8 {
    let (temp, table) = if gpu_c < cpu_c {
        (cpu_c, CPU_LIGHT_TABLE)
    } else {
        (gpu_c, GPU_LIGHT_TABLE)
    };
    let mut mode = if temp < table[0] {
        1
    } else if temp < table[1] {
        2
    } else if temp < table[2] {
        3
    } else {
        4
    };
    // 只对「降温降档」加回差，升温升档立即生效。
    if prev >= 2 && prev <= 4 && mode < prev {
        let boundary = table[(prev as usize) - 2];
        if temp > boundary - LIGHT_HYSTERESIS {
            mode = prev;
        }
    }
    mode
}

/// 智能控制状态机（与官方一致：只做目标去重，不做平滑/滞回）。
pub struct SmartController {
    /// 最近一次下发的目标转速（0 = 尚未下发）。
    last_sent: u16,
}

impl Default for SmartController {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartController {
    pub fn new() -> Self {
        SmartController { last_sent: 0 }
    }

    /// 重新进入智能模式时调用：允许立即下发。
    pub fn reset(&mut self) {
        self.last_sent = 0;
    }

    pub fn last_sent(&self) -> u16 {
        self.last_sent
    }

    /// 记录一次外部下发的目标（例如从设备状态里读到的目标转速）。
    pub fn note_target(&mut self, rpm: u16) {
        self.last_sent = rpm;
    }

    /// 喂入一次温度采样，返回需要下发的目标 RPM。
    ///
    /// `device_target` 是设备 0xEF 上报的当前目标转速（0 表示未知）。
    /// 与官方一致：目标等于设备当前目标时不重复下发；温度缺失时不下发。
    pub fn update(&mut self, temp_c: Option<f32>, cfg: &SmartConfig, device_target: u16) -> Option<u16> {
        let temp = temp_c?;
        let raw = lookup_floor(&cfg.curve, temp);
        let target = raw.clamp(cfg.min_rpm, cfg.max_rpm);
        let reference = if device_target != 0 {
            device_target
        } else {
            self.last_sent
        };
        if target == reference {
            self.last_sent = target;
            return None;
        }
        self.last_sent = target;
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve() -> Vec<(f32, u16)> {
        vec![(30.0, 1200), (60.0, 2000), (90.0, 3300)]
    }

    #[test]
    fn floor_lookup_matches_official() {
        assert_eq!(lookup_floor(&curve(), 20.0), 1200);
        assert_eq!(lookup_floor(&curve(), 30.0), 1200);
        assert_eq!(lookup_floor(&curve(), 59.9), 1200);
        assert_eq!(lookup_floor(&curve(), 60.0), 2000);
        assert_eq!(lookup_floor(&curve(), 90.0), 3300);
        assert_eq!(lookup_floor(&curve(), 120.0), 3300);
        // 官方 BS1 曲线在 40~49.9 之间应保持 1300
        assert_eq!(lookup_floor(DEFAULT_CURVE, 49.9), 1300);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 50.0), 1700);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 85.0), 2700);
    }

    #[test]
    fn parse_curve_roundtrip() {
        let text = SmartConfig::curve_to_string(&curve());
        let parsed = SmartConfig::parse_curve(&text).expect("curve should parse");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1], (60.0, 2000));
        assert!(SmartConfig::parse_curve("30:1200").is_none());
        assert!(SmartConfig::parse_curve("abc").is_none());
        let unsorted = SmartConfig::parse_curve("30:1200,20:1500,50:900").unwrap();
        assert_eq!(unsorted, vec![(20.0, 1500), (30.0, 1200), (50.0, 900)]);
    }

    #[test]
    fn dedupes_against_device_target() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = curve();
        cfg.max_rpm = 3500;
        // 设备已报告 2000 RPM → 不再下发
        assert_eq!(ctl.update(Some(60.0), &cfg, 2000), None);
        // 设备目标为 0（未知）时用本地记忆比较
        let mut ctl2 = SmartController::new();
        assert_eq!(ctl2.update(Some(60.0), &cfg, 0), Some(2000));
        assert_eq!(ctl2.update(Some(61.0), &cfg, 0), None);
        // 温度跨档则下发
        assert_eq!(ctl2.update(Some(90.0), &cfg, 2000), Some(3300));
    }

    #[test]
    fn clamps_to_configured_range() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = vec![(0.0, 100), (60.0, 5000)];
        cfg.min_rpm = 1000;
        cfg.max_rpm = 3000;
        assert_eq!(ctl.update(Some(5.0), &cfg, 0), Some(1000));
        let mut ctl2 = SmartController::new();
        assert_eq!(ctl2.update(Some(99.0), &cfg, 0), Some(3000));
    }

    #[test]
    fn missing_temperature_yields_nothing() {
        let mut ctl = SmartController::new();
        let cfg = SmartConfig::default();
        assert_eq!(ctl.update(None, &cfg, 0), None);
    }

    #[test]
    fn light_mode_uses_hotter_component() {
        // CPU 更热：62℃ → 档 2
        assert_eq!(light_mode(62.0, 58.0, 0), 2);
        // GPU 更热：63℃ → 档 2（GPU 表 60/76/80）
        assert_eq!(light_mode(58.0, 63.0, 0), 2);
        // GPU 77℃ → 档 3（CPU 表 85 才算 3）
        assert_eq!(light_mode(50.0, 77.0, 0), 3);
        // CPU 86℃ → 档 3
        assert_eq!(light_mode(86.0, 60.0, 0), 3);
        // GPU 81℃ → 档 4
        assert_eq!(light_mode(60.0, 81.0, 0), 4);
    }

    #[test]
    fn light_mode_has_hysteresis_when_cooling() {
        // 从档 2 降到 59℃：回差内保持 2
        assert_eq!(light_mode(59.0, 50.0, 2), 2);
        // 降到 58℃ 以下才回到 1
        assert_eq!(light_mode(58.0, 50.0, 2), 1);
        // 升温立即升档
        assert_eq!(light_mode(86.0, 50.0, 2), 3);
    }
}
