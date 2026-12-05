//! 配置持久化（INI），放在 `%APPDATA%\BS1Ctl\config.ini`。

use std::fs;
use std::path::PathBuf;

use crate::protocol::Gear;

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
    /// 窗口位置。
    pub win_x: i32,
    pub win_y: i32,
    /// 上次退出时窗口是否可见（false = 藏在托盘）。
    pub win_visible: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            last_mode: None,
            power_on_start: false,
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
        out.push_str("[window]\n");
        if self.win_x != i32::MIN {
            out.push_str(&format!("win_x={}\n", self.win_x));
        }
        if self.win_y != i32::MIN {
            out.push_str(&format!("win_y={}\n", self.win_y));
        }
        out.push_str(&format!("win_visible={}\n", self.win_visible as u8));
        let _ = fs::write(config_path(), out);
    }
}

fn parse_last_mode(value: &str) -> Option<LastMode> {
    let (kind, num) = value.split_once(':')?;
    match kind {
        "gear" => Gear::from_index(num.parse().ok()?).map(LastMode::Gear),
        "rpm" => Some(LastMode::Realtime(num.parse().ok()?)),
        _ => None,
    }
}
