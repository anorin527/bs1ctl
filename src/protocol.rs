//! Flydigi BS1 散热器串口帧协议。
//!
//! 帧格式（两条传输层共用）：
//! ```text
//! 5A A5 | cmd | len | payload[len-2] | checksum
//! ```
//! - `len` = payload 长度 + 2
//! - `checksum` = (cmd + len + sum(payload)) & 0xFF
//!
//! BLE：通知与写入都是裸帧（无 Report ID 前缀）。
//! USB HID：写入是 32 字节报文 `[0]=0x01 报告ID, [1..n-1]=帧去掉校验, [n]=0,
//! [31]=校验和`；读取是 32 字节报文，首字节 0x03 是报告 ID，帧从 [1] 开始。

// 协议常量/构造器按官方完整命令表保留，当前界面只用其中一部分。
#![allow(dead_code)]

pub const MAGIC0: u8 = 0x5A;
pub const MAGIC1: u8 = 0xA5;

// 命令字
pub const CMD_QUERY_FIRMWARE: u8 = 0x01;
pub const CMD_QUERY_CONFIG_STATE: u8 = 0x02;
pub const CMD_INIT_CONTROLLER: u8 = 0x03;
pub const CMD_QUERY_DEVICE_ID: u8 = 0x04;
pub const CMD_CLEAR_INIT_LATCH: u8 = 0x05;
pub const CMD_FACTORY_REINIT: u8 = 0x06;
pub const CMD_QUERY_CAPABILITY: u8 = 0x07;
pub const CMD_SET_FIXED_GEAR: u8 = 0x08;
pub const CMD_QUERY_RUNTIME_PROFILE: u8 = 0x09;
pub const CMD_SET_RUNTIME_PROFILE: u8 = 0x0A;
pub const CMD_QUERY_IDENTITY_BLOCK: u8 = 0x0B;
pub const CMD_SET_POWER_ON_START: u8 = 0x0C;
pub const CMD_SET_SMART_START_STOP: u8 = 0x0D;
pub const CMD_SET_REALTIME_RPM: u8 = 0x21;
pub const CMD_QUERY_RPM_STATE: u8 = 0x22;
pub const CMD_ENTER_REALTIME: u8 = 0x23;
pub const CMD_EXIT_REALTIME: u8 = 0x24;
pub const CMD_QUERY_WORK_MODE: u8 = 0x25;
pub const CMD_SET_GEAR_RPM: u8 = 0x26;
pub const CMD_QUERY_GEAR_RPM_TABLE: u8 = 0x27;
pub const CMD_RGB_UPLOAD_INIT: u8 = 0x41;
pub const CMD_RGB_CHUNK_WRITE: u8 = 0x42;
pub const CMD_RGB_COMMIT: u8 = 0x43;
pub const CMD_RGB_DYNAMIC_PARAM: u8 = 0x44;
pub const CMD_QUERY_RGB_STATUS: u8 = 0x45;
pub const CMD_RGB_ENABLE: u8 = 0x46;
pub const CMD_RGB_FRAME_WRITE: u8 = 0x47;
pub const CMD_GEAR_LIGHT: u8 = 0x48;
pub const CMD_STATUS_NOTIFY: u8 = 0xEF;

/// 计算校验和。`len` 包含在帧内，所以额外加 2 + payload.len()。
pub fn checksum(cmd: u8, payload: &[u8]) -> u8 {
    let mut sum: u16 = cmd as u16 + (2 + payload.len()) as u16;
    for &b in payload {
        sum += b as u16;
    }
    (sum & 0xFF) as u8
}

/// 组帧。
pub fn build_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(MAGIC0);
    frame.push(MAGIC1);
    frame.push(cmd);
    frame.push((2 + payload.len()) as u8);
    frame.extend_from_slice(payload);
    frame.push(checksum(cmd, payload));
    frame
}

/// 解析出来的帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub command: u8,
    pub payload: Vec<u8>,
    pub checksum_ok: bool,
    /// 原始帧字节（含 5A A5 ... 校验和）。
    pub raw: Vec<u8>,
    /// 帧在输入缓冲区中的起始偏移（0 = 无 Report ID，1 = 带 Report ID）。
    pub offset: usize,
}

/// 从字节流里解析一帧。兼容 BLE 裸帧与 HID 带 Report ID 的裸帧。
pub fn parse_frame(data: &[u8]) -> Option<Frame> {
    let offset = if data.len() >= 2 && data[0] == MAGIC0 && data[1] == MAGIC1 {
        0
    } else if data.len() >= 3 && data[1] == MAGIC0 && data[2] == MAGIC1 {
        1
    } else {
        return None;
    };
    if data.len() < offset + 5 {
        return None;
    }
    let length = data[offset + 3] as usize;
    if length < 2 {
        return None;
    }
    let frame_len = 2 + length + 1;
    if data.len() < offset + frame_len {
        return None;
    }
    let checksum_index = offset + 2 + length;
    let mut sum: u16 = 0;
    for &b in &data[offset + 2..checksum_index] {
        sum += b as u16;
    }
    let payload_len = length - 2;
    let payload = data[offset + 4..offset + 4 + payload_len].to_vec();
    Some(Frame {
        command: data[offset + 2],
        payload,
        checksum_ok: (sum & 0xFF) as u8 == data[checksum_index],
        raw: data[offset..offset + frame_len].to_vec(),
        offset,
    })
}

pub const HID_REPORT_LEN: usize = 32;
pub const HID_OUTPUT_REPORT_ID: u8 = 0x01;
pub const HID_INPUT_REPORT_ID: u8 = 0x03;

/// BS1 专用 HID 报文封装：`[0]=0x01, [1..n-1]=帧去掉校验, [n]=0, [31]=校验和`。
pub fn wrap_hid_report(frame: &[u8]) -> Option<[u8; HID_REPORT_LEN]> {
    let n = frame.len();
    if n < 2 || n >= HID_REPORT_LEN {
        return None;
    }
    let mut report = [0u8; HID_REPORT_LEN];
    report[0] = HID_OUTPUT_REPORT_ID;
    report[1..n].copy_from_slice(&frame[..n - 1]);
    report[n] = 0x00;
    report[HID_REPORT_LEN - 1] = frame[n - 1];
    Some(report)
}

/// 挡位（固件 1..4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gear {
    Quiet = 1,
    Standard = 2,
    Performance = 3,
    Extreme = 4,
}

impl Gear {
    pub fn from_index(index: u8) -> Option<Gear> {
        match index {
            1 => Some(Gear::Quiet),
            2 => Some(Gear::Standard),
            3 => Some(Gear::Performance),
            4 => Some(Gear::Extreme),
            _ => None,
        }
    }

    pub fn name_zh(self) -> &'static str {
        match self {
            Gear::Quiet => "静音",
            Gear::Standard => "标准",
            Gear::Performance => "强劲",
            Gear::Extreme => "超频",
        }
    }
}

/// 0xEF 状态帧解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// 原始挡位字节（BLE 是位域，HID 是 ASCII 挡位码）。
    pub gear_byte: u8,
    /// 模式位域：bit0=1 表示实时/自动转速模式。
    pub mode: u8,
    pub reserved: u8,
    pub current_rpm: u16,
    pub target_rpm: u16,
}

/// 供电模式（官方 FastChargeMode：0xEF 状态帧 gear_byte 的 bit5~6）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMode {
    /// 尚未收到状态帧（供电未知）。
    Unknown,
    /// 5V 供电（无快充）。
    V5,
    /// 9V 快充（QC）。
    V9,
    /// 20V 快充（PD）。
    V20,
}

impl PowerMode {
    pub fn from_gear_byte(gear_byte: u8) -> PowerMode {
        // 官方 GetFastChargeModePulse: Bytes.GetBitValue(msg[4], 5, 2)
        // 0=UNDEFINED 1=NONE(5V) 2=QC(9V) 3=PD(20V)
        match (gear_byte >> 5) & 0x03 {
            1 => PowerMode::V5,
            2 => PowerMode::V9,
            3 => PowerMode::V20,
            _ => PowerMode::Unknown,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            PowerMode::Unknown => "供电未知",
            PowerMode::V5 => "5V 供电",
            PowerMode::V9 => "9V 快充",
            PowerMode::V20 => "20V 快充",
        }
    }

    /// 当前供电下的最高转速（官方 JSON：BS1 5V=2700，9V/20V=3000）。
    pub fn max_rpm(self) -> u16 {
        match self {
            PowerMode::V5 => 2700,
            _ => 3000,
        }
    }

    /// 超频挡是否可用（官方 AllowOverclocking = FastChargeMode != NONE）。
    pub fn turbo_allowed(self) -> bool {
        matches!(self, PowerMode::V9 | PowerMode::V20)
    }
}

impl Status {
    /// 供电模式（0xEF 状态字节 bit5~6）。
    pub fn power_mode(&self) -> PowerMode {
        PowerMode::from_gear_byte(self.gear_byte)
    }

    pub fn parse(payload: &[u8]) -> Option<Status> {
        if payload.len() < 7 {
            return None;
        }
        Some(Status {
            gear_byte: payload[0],
            mode: payload[1],
            reserved: payload[2],
            current_rpm: u16::from_le_bytes([payload[3], payload[4]]),
            target_rpm: u16::from_le_bytes([payload[5], payload[6]]),
        })
    }

    pub fn realtime(&self) -> bool {
        self.mode & 0x01 == 1
    }

    /// 智能启停（0xEF 模式字节的 bit1..3）。
    pub fn smart_start_stop(&self) -> SmartStartStop {
        match self.mode & 0x0E {
            0x02 => SmartStartStop::Off,
            0x04 => SmartStartStop::Immediate,
            0x08 => SmartStartStop::Delayed,
            _ => SmartStartStop::Unknown,
        }
    }

    /// BLE 位域编码：高 4 位最大挡位，低 4 位当前挡位（8/A/C/E）。
    pub fn selected_gear_ble(&self) -> Option<Gear> {
        match self.gear_byte & 0x0F {
            0x8 => Some(Gear::Quiet),
            0xA => Some(Gear::Standard),
            0xC => Some(Gear::Performance),
            0xE => Some(Gear::Extreme),
            _ => None,
        }
    }

    /// USB HID 编码：0x30/0x32/0x34/0x36 = '0'/'2'/'4'/'6'。
    pub fn selected_gear_hid(&self) -> Option<Gear> {
        match self.gear_byte {
            0x30 => Some(Gear::Quiet),
            0x32 => Some(Gear::Standard),
            0x34 => Some(Gear::Performance),
            0x36 => Some(Gear::Extreme),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartStartStop {
    Off,
    Immediate,
    Delayed,
    Unknown,
}

// ---------------------------------------------------------------------------
// 常用命令构造
// ---------------------------------------------------------------------------

pub fn cmd_query_firmware() -> Vec<u8> {
    build_frame(CMD_QUERY_FIRMWARE, &[])
}

pub fn cmd_query_rpm_state() -> Vec<u8> {
    build_frame(CMD_QUERY_RPM_STATE, &[])
}

pub fn cmd_query_gear_table() -> Vec<u8> {
    build_frame(CMD_QUERY_GEAR_RPM_TABLE, &[])
}

pub fn cmd_query_work_mode() -> Vec<u8> {
    build_frame(CMD_QUERY_WORK_MODE, &[])
}

pub fn cmd_query_rgb_status() -> Vec<u8> {
    build_frame(CMD_QUERY_RGB_STATUS, &[])
}

pub fn cmd_set_fixed_gear(gear: Gear) -> Vec<u8> {
    build_frame(CMD_SET_FIXED_GEAR, &[gear as u8])
}

pub fn cmd_enter_realtime() -> Vec<u8> {
    build_frame(CMD_ENTER_REALTIME, &[])
}

pub fn cmd_exit_realtime() -> Vec<u8> {
    build_frame(CMD_EXIT_REALTIME, &[])
}

pub fn cmd_set_realtime_rpm(rpm: u16) -> Vec<u8> {
    build_frame(CMD_SET_REALTIME_RPM, &rpm.to_le_bytes())
}

/// 写四个硬件挡位槽之一并立即选中它。
pub fn cmd_set_gear_rpm(gear_index0: u8, rpm: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(3);
    payload.push(gear_index0);
    payload.extend_from_slice(&rpm.to_le_bytes());
    build_frame(CMD_SET_GEAR_RPM, &payload)
}

pub fn cmd_set_rgb_enable(enabled: bool) -> Vec<u8> {
    build_frame(CMD_RGB_ENABLE, &[if enabled { 1 } else { 0 }])
}

pub fn cmd_set_power_on_start(enabled: bool) -> Vec<u8> {
    build_frame(CMD_SET_POWER_ON_START, &[if enabled { 1 } else { 2 }])
}

/// 0x44「固件内置智能灯效」档位：0=关闭，1..4=温度档，5=超频专用。
///
/// 官方 BS1 进入智能转速后会强制 0x46 开灯，并按温度档位只发这一个字节，
/// 颜色/动画/速率/亮度全部由固件决定（`analysis\out\smart-mode-research.md`）。
/// 0x41 RGB 上传准备（无 payload）。
pub fn cmd_rgb_prepare() -> Vec<u8> {
    build_frame(CMD_RGB_UPLOAD_INIT, &[])
}

/// 0x47 RGB 数据块：payload = [order] + 10 字节数据。
pub fn cmd_rgb_transport_order(order: u8, chunk: &[u8; 10]) -> Vec<u8> {
    let mut payload = [0u8; 11];
    payload[0] = order;
    payload[1..].copy_from_slice(chunk);
    build_frame(CMD_RGB_FRAME_WRITE, &payload)
}

/// 0x43 RGB 提交（无 payload）。
pub fn cmd_rgb_commit() -> Vec<u8> {
    build_frame(CMD_RGB_COMMIT, &[])
}

pub fn cmd_set_smart_light(mode: u8) -> Vec<u8> {
    build_frame(CMD_RGB_DYNAMIC_PARAM, &[mode.min(5)])
}

pub fn cmd_set_smart_start_stop(mode: SmartStartStop) -> Vec<u8> {
    let code = match mode {
        SmartStartStop::Off => 0u8,
        SmartStartStop::Immediate => 1,
        SmartStartStop::Delayed => 2,
        SmartStartStop::Unknown => return Vec::new(),
    };
    build_frame(CMD_SET_SMART_START_STOP, &[code])
}

/// 保活包：实时模式用 0x23 续期，挡位模式只能发 0x45。
pub fn keepalive_frame(realtime: bool, index: u32) -> Vec<u8> {
    if realtime && index % 2 == 0 {
        cmd_enter_realtime()
    } else {
        cmd_query_rgb_status()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn smart_light_frames_match_official_capture() {
        use super::cmd_set_smart_light;
        assert_eq!(cmd_set_smart_light(0), vec![0x5A, 0xA5, 0x44, 0x03, 0x00, 0x47]);
        assert_eq!(cmd_set_smart_light(1), vec![0x5A, 0xA5, 0x44, 0x03, 0x01, 0x48]);
        assert_eq!(cmd_set_smart_light(2), vec![0x5A, 0xA5, 0x44, 0x03, 0x02, 0x49]);
        assert_eq!(cmd_set_smart_light(3), vec![0x5A, 0xA5, 0x44, 0x03, 0x03, 0x4A]);
        assert_eq!(cmd_set_smart_light(4), vec![0x5A, 0xA5, 0x44, 0x03, 0x04, 0x4B]);
    }

    use super::*;

    #[test]
    fn checksum_matches_reference() {
        // 5aa50803010c （静音挡）
        assert_eq!(build_frame(0x08, &[0x01]), vec![0x5A, 0xA5, 0x08, 0x03, 0x01, 0x0C]);
        // 5aa50c030110 （开启通电自启动）
        assert_eq!(
            build_frame(0x0C, &[0x01]),
            vec![0x5A, 0xA5, 0x0C, 0x03, 0x01, 0x10]
        );
        // 动态转速 1300 RPM：5aa52104 1405 + checksum
        let f = cmd_set_realtime_rpm(1300);
        assert_eq!(&f[..6], &[0x5A, 0xA5, 0x21, 0x04, 0x14, 0x05]);
        assert_eq!(f[6], checksum(0x21, &[0x14, 0x05]));
    }

    #[test]
    fn power_mode_bits() {
        // 0x68 = 0b0110_1000 → bit5~6 = 11 → PD 20V
        assert_eq!(PowerMode::from_gear_byte(0x68), PowerMode::V20);
        // 0x48 = 0b0100_1000 → bit5~6 = 10 → QC 9V
        assert_eq!(PowerMode::from_gear_byte(0x48), PowerMode::V9);
        // 0x28 = 0b0010_1000 → bit5~6 = 01 → 5V
        assert_eq!(PowerMode::from_gear_byte(0x28), PowerMode::V5);
        // 0x08 → 00 → 未知
        assert_eq!(PowerMode::from_gear_byte(0x08), PowerMode::Unknown);
        assert_eq!(PowerMode::V5.max_rpm(), 2700);
        assert_eq!(PowerMode::V9.max_rpm(), 3000);
        assert!(!PowerMode::V5.turbo_allowed());
        assert!(PowerMode::V20.turbo_allowed());
    }

    #[test]
    fn parse_status_frame() {
        // 真机抓包：5aa5ef0b 68020114051405 5ad6 c7
        let data = [0x5A, 0xA5, 0xEF, 0x0B, 0x68, 0x02, 0x01, 0x14, 0x05, 0x14, 0x05, 0x5A, 0xD6, 0xC7];
        let frame = parse_frame(&data).expect("frame");
        assert_eq!(frame.command, CMD_STATUS_NOTIFY);
        assert!(frame.checksum_ok);
        let st = Status::parse(&frame.payload).expect("status");
        assert_eq!(st.current_rpm, 1300);
        assert_eq!(st.target_rpm, 1300);
        assert_eq!(st.gear_byte, 0x68);
        assert_eq!(st.selected_gear_ble(), Some(Gear::Quiet));
        assert!(!st.realtime());
    }

    #[test]
    fn hid_report_layout() {
        let frame = build_frame(0x08, &[0x02]); // 5aa50803020d，len=6
        let report = wrap_hid_report(&frame).unwrap();
        assert_eq!(report[0], 0x01); // Output Report ID
        assert_eq!(&report[1..6], &frame[..5]); // 帧去掉校验字节
        assert_eq!(report[6], 0x00); // 原本的校验位置清零
        assert_eq!(report[31], frame[5]); // 校验和挪到最后一字节

        // 输入方向：Report ID 前缀 + 原始帧（校验留在原位）。
        let mut input = vec![HID_INPUT_REPORT_ID];
        input.extend_from_slice(&frame);
        let parsed = parse_frame(&input).expect("input frame");
        assert!(parsed.checksum_ok);
        assert_eq!(parsed.command, 0x08);
        assert_eq!(parsed.payload, vec![0x02]);
    }

    #[test]
    fn gear_encodings() {
        let ble = Status::parse(&[0x6A, 0x02, 0, 0x2C, 0x01, 0x2C, 0x01]).unwrap();
        assert_eq!(ble.selected_gear_ble(), Some(Gear::Standard));
        let hid = Status::parse(&[0x34, 0x02, 0, 0x2C, 0x01, 0x2C, 0x01]).unwrap();
        assert_eq!(hid.selected_gear_hid(), Some(Gear::Performance));
    }
}
