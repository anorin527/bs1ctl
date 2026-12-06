//! 智能转速控制。
//!
//! 曲线来源与官方一致（`analysis\out\smart-mode-research.md`）：
//! - 温度取 CPU/GPU 中更热的那个；
//! - 官方原版用 floor 查表（会以 300 RPM 为单位跳变），本实现改为**线性插值 + 平滑 + 限速**，
//!   恢复「无极变速」的手感：节点值与官方一致，节点之间连续过渡，每秒最多变化约 280 RPM；
//! - 每 500ms 计算一次目标转速，只有与设备 0xEF 上报目标差 ≥12 RPM 时才发 0x21；
//! - 智能灯效仍按官方温档（1..4）切换：进入智能时强制 0x46 开灯 + 按温档发 0x44。

use std::time::Duration;

/// 官方配置文件曲线（官方安装目录 config/bs/intelligent_thermalv4.json，BS1，5V/9V/20V 节点相同）。
pub const OFFICIAL_CONFIG_CURVE: &[(f32, u16)] = &[
    (30.0, 1300),
    (40.0, 1300),
    (50.0, 1700),
    (60.0, 2100),
    (70.0, 2400),
    (80.0, 2700),
    (90.0, 2700),
    (100.0, 2700),
];

/// 官方内置兜底曲线（反编译 IntelligentThermalConfig.GetTempSpeedPoints 的 fallback，
/// 原值 (90,3600)(100,4000) 已按 BS1 maxRPM=2700 裁剪）。官方界面 60°C 显示 ~1740rpm 与此吻合。
pub const OFFICIAL_FALLBACK_CURVE: &[(f32, u16)] = &[
    (30.0, 1300),
    (40.0, 1300),
    (50.0, 1300),
    (60.0, 1600),
    (70.0, 2000),
    (80.0, 2700),
    (90.0, 2700),
    (100.0, 2700),
];

/// 出厂默认曲线：采用官方兜底（温和）曲线。
pub const DEFAULT_CURVE: &[(f32, u16)] = OFFICIAL_CONFIG_CURVE;

/// 按供电档位生成出厂默认曲线：
/// - 5V（上限 2700）：官方配置曲线原样；
/// - 9V/20V 快充（上限 3000）：80°C 及以上的节点抬到供电上限 3000。
pub fn default_curve(power_max: u16) -> Vec<(f32, u16)> {
    let mut curve = OFFICIAL_CONFIG_CURVE.to_vec();
    if power_max > DEFAULT_MAX_RPM {
        for (temp, rpm) in curve.iter_mut() {
            if *temp >= 80.0 {
                *rpm = power_max;
            }
        }
    }
    curve
}

/// BS1 曲线下限（官方 JSON minRPM=1000；曲线节点最低 1300）。
pub const DEFAULT_MIN_RPM: u16 = 1000;
/// BS1 曲线上限（官方 JSON maxRPM=2700；9v/20v 为 3000）。
pub const DEFAULT_MAX_RPM: u16 = 2700;

/// 官方采样/下发周期：配置页打开时 500ms。
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
/// 智能目标更新的最小步进周期：比温度采样快 5 倍，目标转速按 20 RPM 微步进，
/// 让指针/目标数字连续移动而不是 100 RPM 一跳。
pub const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// 目标转速平滑系数（每 500ms 向目标靠近 35%）。
const SMOOTH_ALPHA: f32 = 0.35;
/// 每个 TICK_INTERVAL（100ms）最多变化多少 RPM（≈200 RPM/s），比官方更平滑，减少转速突变对风扇的冲击。
const MAX_STEP_RPM: f32 = 20.0;
/// 目标与设备目标的死区：小于该值不重复下发（防止 0x21 刷屏）。
const DEADBAND_RPM: u16 = 12;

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

/// 官方 `FuzzyDict.Find` 的语义：floor 查表——取「≤ 当前温度的最大温度点」的 RPM。
/// 保留给对照/测试用；实际下发用 `lookup_interpolated`（无极过渡）。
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

/// 线性插值查表：节点之间连续过渡（这就是「无极变速」手感的来源）。
/// 低于首点取首值，高于末点取末值。
pub fn lookup_interpolated(curve: &[(f32, u16)], temp_c: f32) -> f32 {
    if curve.is_empty() {
        return DEFAULT_MIN_RPM as f32;
    }
    if temp_c <= curve[0].0 {
        return curve[0].1 as f32;
    }
    let last = curve.len() - 1;
    if temp_c >= curve[last].0 {
        return curve[last].1 as f32;
    }
    for i in 0..last {
        let (t0, r0) = curve[i];
        let (t1, r1) = curve[i + 1];
        if temp_c >= t0 && temp_c <= t1 {
            let span = t1 - t0;
            if span <= f32::EPSILON {
                return r1 as f32;
            }
            let k = (temp_c - t0) / span;
            return r0 as f32 + (r1 as f32 - r0 as f32) * k;
        }
    }
    curve[last].1 as f32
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

/// 智能控制状态机：线性插值 + 指数平滑 + 每周期限速 + 死区去重。
/// 效果是转速连续变化（无极），而不是按曲线节点跳挡。
pub struct SmartController {
    /// 最近一次下发的目标转速（0 = 尚未下发）。
    last_sent: u16,
    /// 平滑后的转速（f32，便于小步渐进）。
    smooth: Option<f32>,
}

impl Default for SmartController {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartController {
    pub fn new() -> Self {
        SmartController {
            last_sent: 0,
            smooth: None,
        }
    }

    /// 重新进入智能模式时调用：允许立即下发、从当前点开始平滑。
    pub fn reset(&mut self) {
        self.last_sent = 0;
        self.smooth = None;
    }

    pub fn last_sent(&self) -> u16 {
        self.last_sent
    }

    /// 记录一次外部下发的目标（例如从设备状态里读到的目标转速）。
    pub fn note_target(&mut self, rpm: u16) {
        self.last_sent = rpm;
        if rpm > 0 {
            self.smooth = Some(rpm as f32);
        }
    }

    /// 平滑后的转速（没有采样时为 None）。
    pub fn smoothed(&self) -> Option<f32> {
        self.smooth
    }

    /// 喂入一次温度采样，返回需要下发的目标 RPM。
    ///
    /// `device_target` 是设备 0xEF 上报的当前目标转速（0 表示未知）。
    pub fn update(&mut self, temp_c: Option<f32>, cfg: &SmartConfig, device_target: u16) -> Option<u16> {
        let temp = temp_c?;
        let raw = lookup_interpolated(&cfg.curve, temp).clamp(cfg.min_rpm as f32, cfg.max_rpm as f32);
        // 首次进入智能模式时从设备当前目标转速开始平滑（官方也是从设备当前状态继续），
        // 避免「刚开智能就瞬间跳一大截」。
        let prev = self.smooth.unwrap_or(if device_target > 0 {
            device_target as f32
        } else {
            raw
        });
        // 指数平滑
        let mut next = prev + (raw - prev) * SMOOTH_ALPHA;
        // 每周期限速（避免温度突变导致转速瞬间跳变）
        let delta = next - prev;
        if delta.abs() > MAX_STEP_RPM {
            next = prev + MAX_STEP_RPM * delta.signum();
        }
        self.smooth = Some(next);
        let target = next.round().clamp(0.0, u16::MAX as f32) as u16;

        let reference = if device_target != 0 {
            device_target
        } else {
            self.last_sent
        };
        if reference != 0 && (target as i32 - reference as i32).abs() < DEADBAND_RPM as i32 {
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
    fn default_curve_follows_power_mode() {
        let slow = default_curve(2700);
        assert_eq!(slow, OFFICIAL_CONFIG_CURVE.to_vec());
        let fast = default_curve(3000);
        assert_eq!(fast[0], (30.0, 1300));
        assert_eq!(fast[5], (80.0, 3000));
        assert_eq!(fast[6], (90.0, 3000));
        assert_eq!(fast[7], (100.0, 3000));
    }

    #[test]
    fn floor_lookup_matches_official() {
        assert_eq!(lookup_floor(&curve(), 20.0), 1200);
        assert_eq!(lookup_floor(&curve(), 30.0), 1200);
        assert_eq!(lookup_floor(&curve(), 59.9), 1200);
        assert_eq!(lookup_floor(&curve(), 60.0), 2000);
        assert_eq!(lookup_floor(&curve(), 90.0), 3300);
        assert_eq!(lookup_floor(&curve(), 120.0), 3300);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 20.0), 1300);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 49.9), 1300);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 60.0), 2100);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 70.0), 2400);
        assert_eq!(lookup_floor(DEFAULT_CURVE, 85.0), 2700);
    }

    #[test]
    fn interpolation_is_continuous() {
        // 30..60 之间 1200→2000，45℃ 中点应为 1600
        assert!((lookup_interpolated(&curve(), 45.0) - 1600.0).abs() < 0.5);
        assert!((lookup_interpolated(&curve(), 52.5) - 1800.0).abs() < 0.5);
        // 节点处保持一致
        assert!((lookup_interpolated(&curve(), 60.0) - 2000.0).abs() < 0.01);
        // 越界取端点
        assert!((lookup_interpolated(&curve(), 20.0) - 1200.0).abs() < 0.01);
        assert!((lookup_interpolated(&curve(), 120.0) - 3300.0).abs() < 0.01);
        // 官方温和曲线：55℃ → 1300 + (1600-1300)*0.5 = 1450
        // 官方曲线 50°C→1700、60°C→2100：55°C 应为 1900。
        assert!((lookup_interpolated(DEFAULT_CURVE, 55.0) - 1900.0).abs() < 0.5);
    }

    #[test]
    fn smoothing_ramps_instead_of_jumping() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = curve();
        cfg.max_rpm = 3500;
        cfg.min_rpm = 1000;
        // 首次 60℃：直接给 2000（无平滑历史）
        assert_eq!(ctl.update(Some(60.0), &cfg, 0), Some(2000));
        // 温度突然升到 90℃：第一拍最多 +20 → 2020，而不是直接 3300
        let first = ctl.update(Some(90.0), &cfg, 0).unwrap();
        assert!(first > 2000 && first <= 2000 + MAX_STEP_RPM as u16);
        // 继续多拍后逐步逼近 3300（每拍最多 +20）
        let mut last = first;
        let mut sends = 1;
        for _ in 0..90 {
            if let Some(v) = ctl.update(Some(90.0), &cfg, 0) {
                last = v;
                sends += 1;
            }
        }
        assert!(last >= 3200 && last <= 3300, "final={last}");
        assert!(sends >= 5, "sends={sends}");
    }

    #[test]
    fn dedupes_against_device_target() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = curve();
        cfg.max_rpm = 3500;
        assert_eq!(ctl.update(Some(60.0), &cfg, 2000), None);
        let mut ctl2 = SmartController::new();
        assert_eq!(ctl2.update(Some(60.0), &cfg, 0), Some(2000));
        assert_eq!(ctl2.update(Some(60.2), &cfg, 0), None);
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
        assert_eq!(light_mode(62.0, 58.0, 0), 2);
        assert_eq!(light_mode(58.0, 63.0, 0), 2);
        assert_eq!(light_mode(50.0, 77.0, 0), 3);
        assert_eq!(light_mode(86.0, 60.0, 0), 3);
        assert_eq!(light_mode(60.0, 81.0, 0), 4);
    }

    #[test]
    fn light_mode_has_hysteresis_when_cooling() {
        assert_eq!(light_mode(59.0, 50.0, 2), 2);
        assert_eq!(light_mode(58.0, 50.0, 2), 1);
        assert_eq!(light_mode(86.0, 50.0, 2), 3);
    }
}
