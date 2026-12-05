//! 智能转速控制：温度 → 曲线插值 → 实时模式目标 RPM（带平滑、滞回、限速）。
//!
//! 曲线默认参考官方 `intelligent_thermalv4.json` 的形状（BS1 约 30℃ 起转、95℃ 接近满载），
//! 但做了更平滑的线性插值；用户可在 config.ini 里用
//! `smart_curve=30:1200,45:1500,55:1800,65:2200,75:2700,85:3100,95:3500` 覆盖。

use std::time::{Duration, Instant};

/// 默认曲线：（温度 ℃，目标 RPM）。
pub const DEFAULT_CURVE: &[(f32, u16)] = &[
    (30.0, 1200),
    (40.0, 1350),
    (50.0, 1600),
    (60.0, 2000),
    (70.0, 2400),
    (80.0, 2900),
    (90.0, 3300),
    (100.0, 3500),
];

pub const DEFAULT_MIN_RPM: u16 = 800;
pub const DEFAULT_MAX_RPM: u16 = 3500;
/// 两次下发 0x21 之间的最小间隔（固件需要时间消化实时转速）。
pub const APPLY_INTERVAL: Duration = Duration::from_millis(1500);
/// 两次采样之间的间隔。
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
/// 温度指数平滑系数（新值权重）。
const SMOOTH_ALPHA: f32 = 0.35;

#[derive(Debug, Clone)]
pub struct SmartConfig {
    pub enabled: bool,
    pub curve: Vec<(f32, u16)>,
    pub min_rpm: u16,
    pub max_rpm: u16,
    /// 目标变化小于该值时不下发，避免风扇频繁加减速。
    pub deadband_rpm: u16,
}

impl Default for SmartConfig {
    fn default() -> Self {
        SmartConfig {
            enabled: false,
            curve: DEFAULT_CURVE.to_vec(),
            min_rpm: DEFAULT_MIN_RPM,
            max_rpm: DEFAULT_MAX_RPM,
            deadband_rpm: 100,
        }
    }
}

impl SmartConfig {
    /// 从配置字符串解析曲线（`30:1200,55:1800`）；至少 2 个点才算有效。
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
        // 去重同温度点，保留后写的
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

/// 曲线线性插值；低于首点取首值，高于末点取末值。
pub fn interpolate(curve: &[(f32, u16)], temp_c: f32) -> u16 {
    if curve.is_empty() {
        return DEFAULT_MIN_RPM;
    }
    if let Some(first) = curve.first() {
        if temp_c <= first.0 {
            return first.1;
        }
    }
    if let Some(last) = curve.last() {
        if temp_c >= last.0 {
            return last.1;
        }
    }
    for pair in curve.windows(2) {
        let (t0, r0) = pair[0];
        let (t1, r1) = pair[1];
        if temp_c >= t0 && temp_c <= t1 {
            let span = (t1 - t0).max(0.1);
            let ratio = (temp_c - t0) / span;
            let rpm = r0 as f32 + (r1 as f32 - r0 as f32) * ratio;
            return rpm.round() as u16;
        }
    }
    curve.last().map(|p| p.1).unwrap_or(DEFAULT_MIN_RPM)
}

/// 智能控制状态机。
pub struct SmartController {
    filtered: Option<f32>,
    /// 最近一次实际下发的目标转速（0 = 尚未下发）。
    last_sent: u16,
    last_apply: Option<Instant>,
}

impl Default for SmartController {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartController {
    pub fn new() -> Self {
        SmartController {
            filtered: None,
            last_sent: 0,
            last_apply: None,
        }
    }

    /// 重新进入智能模式时调用：丢弃平滑历史，允许立即下发。
    pub fn reset(&mut self) {
        self.filtered = None;
        self.last_sent = 0;
        self.last_apply = None;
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
    /// `None` 表示本次无需下发（温度缺失 / 变化在滞回带内 / 距上次下发太近）。
    pub fn update(&mut self, temp_c: Option<f32>, cfg: &SmartConfig, now: Instant) -> Option<u16> {
        let temp = temp_c?;
        let filtered = match self.filtered {
            Some(prev) => prev * (1.0 - SMOOTH_ALPHA) + temp * SMOOTH_ALPHA,
            None => temp,
        };
        self.filtered = Some(filtered);

        let raw = interpolate(&cfg.curve, filtered);
        let target = raw.clamp(cfg.min_rpm, cfg.max_rpm);

        let far_enough = self.last_sent == 0
            || (target as i32 - self.last_sent as i32).unsigned_abs() as u16 >= cfg.deadband_rpm;
        if !far_enough {
            return None;
        }
        if let Some(last) = self.last_apply {
            if now.saturating_duration_since(last) < APPLY_INTERVAL {
                return None;
            }
        }
        self.last_sent = target;
        self.last_apply = Some(now);
        Some(target)
    }

    /// 当前平滑后的温度（用于界面展示）。
    pub fn filtered_temp(&self) -> Option<f32> {
        self.filtered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve() -> Vec<(f32, u16)> {
        vec![(30.0, 1200), (60.0, 2000), (90.0, 3300)]
    }

    #[test]
    fn interpolates_between_points() {
        assert_eq!(interpolate(&curve(), 20.0), 1200);
        assert_eq!(interpolate(&curve(), 30.0), 1200);
        assert_eq!(interpolate(&curve(), 45.0), 1600);
        assert_eq!(interpolate(&curve(), 60.0), 2000);
        assert_eq!(interpolate(&curve(), 75.0), 2650);
        assert_eq!(interpolate(&curve(), 90.0), 3300);
        assert_eq!(interpolate(&curve(), 120.0), 3300);
    }

    #[test]
    fn parse_curve_roundtrip() {
        let text = SmartConfig::curve_to_string(&curve());
        let parsed = SmartConfig::parse_curve(&text).expect("curve should parse");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1], (60.0, 2000));
        assert!(SmartConfig::parse_curve("30:1200").is_none());
        assert!(SmartConfig::parse_curve("abc").is_none());
        // 输入顺序可以乱，解析时按温度排序
        let unsorted = SmartConfig::parse_curve("30:1200,20:1500,50:900").unwrap();
        assert_eq!(unsorted, vec![(20.0, 1500), (30.0, 1200), (50.0, 900)]);
    }

    #[test]
    fn deadband_and_interval_limit() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = curve();
        cfg.deadband_rpm = 100;
        let t0 = Instant::now();

        // 首次立即下发
        let first = ctl.update(Some(60.0), &cfg, t0).expect("first apply");
        assert_eq!(first, 2000);
        // 温度小变化在滞回带内不下发
        assert_eq!(
            ctl.update(Some(61.0), &cfg, t0 + Duration::from_secs(2)),
            None
        );
        // 大幅升温：小幅平滑后下发
        let second = ctl
            .update(Some(90.0), &cfg, t0 + Duration::from_secs(3))
            .expect("second apply");
        assert!(second > 2400);
        // 紧接着（1 秒内）的大变化被限速忽略
        assert_eq!(
            ctl.update(Some(95.0), &cfg, t0 + Duration::from_secs(4)),
            None
        );
    }

    #[test]
    fn clamps_to_configured_range() {
        let mut ctl = SmartController::new();
        let mut cfg = SmartConfig::default();
        cfg.curve = vec![(0.0, 100), (100.0, 5000)];
        cfg.min_rpm = 1000;
        cfg.max_rpm = 3000;
        let now = Instant::now();
        assert_eq!(ctl.update(Some(5.0), &cfg, now), Some(1000));
        let mut ctl2 = SmartController::new();
        assert_eq!(ctl2.update(Some(99.0), &cfg, now), Some(3000));
    }

    #[test]
    fn missing_temperature_yields_nothing() {
        let mut ctl = SmartController::new();
        let cfg = SmartConfig::default();
        assert_eq!(ctl.update(None, &cfg, Instant::now()), None);
    }
}
