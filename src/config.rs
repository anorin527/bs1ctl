use std::fs;
use std::path::PathBuf;

use crate::protocol::Gear;
use crate::rgb::{LightSettings, Rgb, RgbMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastMode {
    Gear(Gear),
    Realtime(u16),
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    /// 上次用户选择的挡位 / 实时转速，用于重连后恢复。
    pub last_mode: Option<LastMode>,
    /// 通电自启（设备侧设置，0x0C）。设备不提供回读，只能记录最后写入值。
    pub power_on_start: bool,
    /// 智能转速是否开启（重连 / 重启后自动恢复）。
    pub smart_enabled: bool,
    /// 智能转速曲线覆盖（None = 使用内置默认曲线）。
    pub smart_curve: Option<Vec<(f32, u16)>>,
    /// 自定义灯效设置（非智能模式）。
    pub light: LightSettings,
    /// 窗口位置（i32::MIN 表示未记录）。
    pub win_x: i32,
    pub win_y: i32,
    /// 上次退出时窗口是否可见（false = 收在托盘里）。
    pub win_visible: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            last_mode: None,
            power_on_start: false,
            smart_enabled: false,
            smart_curve: None,
            light: LightSettings::default(),
            win_x: i32::MIN,
            win_y: i32::MIN,
            win_visible: true,
        }
    }
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("BS1Ctl")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.ini")
}

impl AppConfig {
    pub fn load() -> AppConfig {
        let mut cfg = AppConfig::default();
        let Ok(text) = fs::read_to_string(config_path()) else {
            return cfg;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let key = key.trim();
            let value = value.trim();
            match key {
                "last_mode" => cfg.last_mode = parse_last_mode(value),
                "power_on_start" => cfg.power_on_start = value == "1",
                "smart_enabled" => cfg.smart_enabled = value == "1",
                "smart_curve" => cfg.smart_curve = crate::smart::SmartConfig::parse_curve(value),
                "light_mode" => cfg.light.mode = RgbMode::from_u8(value.parse().unwrap_or(0)),
                "light_color" => {
                    if let Some((r, g, b)) = parse_color(value) {
                        cfg.light.color = Rgb::new(r, g, b);
                    }
                }
                "light_brightness" => {
                    cfg.light.brightness = value.parse::<u8>().unwrap_or(100).min(100)
                }
                "win_x" => cfg.win_x = value.parse().unwrap_or(i32::MIN),
                "win_y" => cfg.win_y = value.parse().unwrap_or(i32::MIN),
                "win_visible" => cfg.win_visible = value != "0",
                _ => {}
            }
        }
        cfg
    }

    pub fn save(&self) {
        let _ = fs::create_dir_all(config_dir());
        let mut out = String::new();
        out.push_str("; BS1 散热器控制 - 配置\n[app]\n");
        if let Some(mode) = self.last_mode {
            let value = match mode {
                LastMode::Gear(g) => format!("gear:{}", g as u8),
                LastMode::Realtime(rpm) => format!("rpm:{rpm}"),
            };
            out.push_str(&format!("last_mode={value}\n"));
        }
        out.push_str(&format!("power_on_start={}\n", self.power_on_start as u8));
        out.push_str(&format!("smart_enabled={}\n", self.smart_enabled as u8));
        if let Some(curve) = &self.smart_curve {
            out.push_str(&format!(
                "smart_curve={}\n",
                crate::smart::SmartConfig::curve_to_string(curve)
            ));
        }
        if self.win_x != i32::MIN && self.win_y != i32::MIN {
            out.push_str(&format!("win_x={}\nwin_y={}\n", self.win_x, self.win_y));
        }
        out.push_str(&format!("light_mode={}\n", self.light.mode as u8));
        out.push_str(&format!(
            "light_color={},{},{}\n",
            self.light.color.r, self.light.color.g, self.light.color.b
        ));
        out.push_str(&format!("light_brightness={}\n", self.light.brightness));
        out.push_str(&format!("win_visible={}\n", self.win_visible as u8));
        let _ = fs::write(config_path(), out);
    }
}

fn parse_color(value: &str) -> Option<(u8, u8, u8)> {
    let mut parts = value.split(',');
    let r = parts.next()?.trim().parse().ok()?;
    let g = parts.next()?.trim().parse().ok()?;
    let b = parts.next()?.trim().parse().ok()?;
    Some((r, g, b))
}

fn parse_last_mode(value: &str) -> Option<LastMode> {
    let (kind, num) = value.split_once(':')?;
    match kind {
        "gear" => Gear::from_index(num.parse().ok()?).map(LastMode::Gear),
        "rpm" => Some(LastMode::Realtime(num.parse().ok()?)),
        _ => None,
    }
}
