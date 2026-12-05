//! BS1 自定义灯效：306 字节 RGBConfig + 0x41 / 0x47×N / 0x43 上传序列。
//!
//! 协议来自 `analysis\out\rgb-protocol-design.md`（反编译 + THRM 真机验证）：
//! - 帧布局：`00 02 | LoopStart 0 | LoopEnd | LoopTime | LightScale | 10 组 × 10 关键帧 × RGB`，
//!   共 6 + 300 = 306 字节，颜色顺序 R,G,B，亮度不预乘；
//! - 上传：0x41 准备 → 0x47 × 31（payload = [order] + 10 字节数据，末块补零）→ 0x43 提交；
//! - 开灯 / 关灯：0x46 01 / 0x46 00；智能模式（0x44）时跳过帧上传。

use crate::protocol;

/// 完整灯效帧长度（BS1 固定 10 组）。
pub const RGB_FRAME_LEN: usize = 306;
/// 每组灯珠的关键帧数量。
pub const KEYFRAMES: usize = 10;
/// 灯珠组数量（官方固定 10 组）。
pub const LED_GROUPS: usize = 10;
/// 帧头长度（Version2 + LoopStart + LoopEnd + LoopTime + LightScale）。
pub const HEADER_LEN: usize = 6;
/// 固件实际读取的物理灯珠数量（后续组会被忽略）。
pub const PHYSICAL_LEDS: usize = 6;
/// 0x47 每块数据长度。
pub const CHUNK_LEN: usize = 10;

/// 固定版本号 `00 02`。
const VER: [u8; 2] = [0x00, 0x02];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RgbMode {
    Pure = 0,
    Breathe = 1,
    Twinkling = 2,
    Fade = 3,
    Intelligent = 4,
    Stop = 5,
}

impl RgbMode {
    pub fn from_u8(value: u8) -> RgbMode {
        match value {
            1 => RgbMode::Breathe,
            2 => RgbMode::Twinkling,
            3 => RgbMode::Fade,
            4 => RgbMode::Intelligent,
            5 => RgbMode::Stop,
            _ => RgbMode::Pure,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            RgbMode::Pure => "恒亮",
            RgbMode::Breathe => "呼吸",
            RgbMode::Twinkling => "闪烁",
            RgbMode::Fade => "渐变",
            RgbMode::Intelligent => "智能",
            RgbMode::Stop => "关闭",
        }
    }

    /// 界面上可选的静态灯效（不含由智能转速接管的「智能」）。
    pub const UI_MODES: [RgbMode; 5] = [
        RgbMode::Pure,
        RgbMode::Breathe,
        RgbMode::Twinkling,
        RgbMode::Fade,
        RgbMode::Stop,
    ];

    /// 呼吸 / 渐变的速度：FAST=5、MIDDIUM=10、SLOW=15；闪烁：2/6/10。
    /// 界面暂不提供速度选项，固定 MIDDIUM。
    fn loop_time(self) -> u8 {
        match self {
            RgbMode::Breathe | RgbMode::Fade => 10,
            RgbMode::Twinkling => 6,
            _ => 15,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Rgb { r, g, b }
    }

    pub fn scaled(self, percent: u8) -> Rgb {
        let k = percent.min(100) as u32 * 255 / 100;
        Rgb {
            r: (self.r as u32 * k / 255) as u8,
            g: (self.g as u32 * k / 255) as u8,
            b: (self.b as u32 * k / 255) as u8,
        }
    }

    pub fn as_array(self) -> [u8; 3] {
        [self.r, self.g, self.b]
    }
}

/// 界面预设色（18 个，两行各 9 个）。
pub const PALETTE: [Rgb; 18] = [
    Rgb::new(255, 255, 255),
    Rgb::new(255, 214, 170),
    Rgb::new(255, 59, 48),
    Rgb::new(255, 149, 0),
    Rgb::new(255, 204, 0),
    Rgb::new(52, 199, 89),
    Rgb::new(50, 215, 200),
    Rgb::new(0, 122, 255),
    Rgb::new(175, 82, 222),
    Rgb::new(255, 105, 180),
    Rgb::new(255, 45, 85),
    Rgb::new(162, 132, 94),
    Rgb::new(142, 142, 147),
    Rgb::new(76, 194, 255),
    Rgb::new(0, 255, 170),
    Rgb::new(88, 86, 214),
    Rgb::new(255, 215, 64),
    Rgb::new(90, 200, 250),
];

/// 灯效设置（持久化到 config.ini）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightSettings {
    pub mode: RgbMode,
    pub color: Rgb,
    pub brightness: u8,
}

impl Default for LightSettings {
    fn default() -> Self {
        LightSettings {
            mode: RgbMode::Pure,
            color: Rgb::new(76, 194, 255),
            brightness: 100,
        }
    }
}

impl LightSettings {
    /// 稳定哈希，用于去重（避免每次重连都擦写 flash）。
    pub fn signature(&self) -> u32 {
        (self.mode as u32) << 24
            | (self.brightness as u32) << 16
            | (self.color.r as u32) << 8
            | self.color.b as u32
            | ((self.color.g as u32) << 4)
    }
}

/// 把设置渲染成 306 字节灯效帧。
pub fn build_config_frame(settings: &LightSettings) -> [u8; RGB_FRAME_LEN] {
    let mut frame = [0u8; RGB_FRAME_LEN];
    let mode = settings.mode;
    // 亮度 0..100，官方不预乘，固件自己缩放。
    let light_scale = settings.brightness.min(100);
    let (loop_start, loop_end, loop_time) = match mode {
        RgbMode::Stop => (0u8, 0u8, 15u8),
        RgbMode::Pure => (0u8, 0u8, 15u8),
        RgbMode::Breathe => (0u8, 1u8, mode.loop_time()),
        RgbMode::Twinkling => (0u8, 1u8, mode.loop_time()),
        RgbMode::Fade => (0u8, 3u8, mode.loop_time()),
        RgbMode::Intelligent => (0u8, 0u8, 15u8),
    };
    frame[0] = VER[0];
    frame[1] = VER[1];
    frame[2] = loop_start;
    frame[3] = loop_end;
    frame[4] = loop_time;
    frame[5] = light_scale;

    let main = settings.color;
    for led in 0..LED_GROUPS {
        let base = HEADER_LEN + led * KEYFRAMES * 3;
        for kf in 0..KEYFRAMES {
            let color = match mode {
                RgbMode::Pure => {
                    if kf == 0 {
                        main
                    } else {
                        Rgb::new(0, 0, 0)
                    }
                }
                RgbMode::Breathe | RgbMode::Twinkling => {
                    if kf > 2 {
                        Rgb::new(0, 0, 0)
                    } else if kf % 2 == 1 {
                        main
                    } else {
                        Rgb::new(0, 0, 0)
                    }
                }
                RgbMode::Fade => {
                    // 两个颜色交替：主色 / 30% 主色，形成柔和渐变。
                    if kf > 3 {
                        Rgb::new(0, 0, 0)
                    } else if kf % 2 == 0 {
                        main
                    } else {
                        main.scaled(30)
                    }
                }
                RgbMode::Stop | RgbMode::Intelligent => Rgb::new(0, 0, 0),
            };
            let off = base + kf * 3;
            frame[off] = color.r;
            frame[off + 1] = color.g;
            frame[off + 2] = color.b;
        }
    }
    frame
}

/// 生成完整上传序列：0x41 准备 → 0x47 × 31 → 0x43 提交。
pub fn upload_frames(settings: &LightSettings) -> Vec<Vec<u8>> {
    let frame = build_config_frame(settings);
    let mut out = Vec::with_capacity(2 + RGB_FRAME_LEN.div_ceil(CHUNK_LEN));
    out.push(protocol::cmd_rgb_prepare());
    let mut offset = 0usize;
    let mut order = 0u8;
    while offset < RGB_FRAME_LEN {
        let end = (offset + CHUNK_LEN).min(RGB_FRAME_LEN);
        let mut chunk = [0u8; CHUNK_LEN];
        chunk[..end - offset].copy_from_slice(&frame[offset..end]);
        out.push(protocol::cmd_rgb_transport_order(order, &chunk));
        offset = end;
        order = order.wrapping_add(1);
    }
    out.push(protocol::cmd_rgb_commit());
    out
}

/// 关闭灯光的命令（只发 0x46 00，不上传帧）。
pub fn stop_frames() -> Vec<Vec<u8>> {
    vec![protocol::cmd_set_rgb_enable(false)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_blue_matches_official_frame() {
        // 官方配置文件实测样本：恒亮蓝，LoopEnd=0、LoopTime=15、LightScale=100，
        // 每组 Unit[0] = (0,0,255)；这里按官方默认（每组 Unit[0]=蓝）构造后比对帧头与首块。
        let settings = LightSettings {
            mode: RgbMode::Pure,
            color: Rgb::new(0, 0, 255),
            brightness: 100,
        };
        let frame = build_config_frame(&settings);
        assert_eq!(&frame[..6], &[0x00, 0x02, 0x00, 0x00, 0x0f, 0x64]);
        // 第一组 Unit[0] = 00 00 FF
        assert_eq!(&frame[6..9], &[0x00, 0x00, 0xFF]);
        // 第一组 Unit[1..] 全 0
        assert_eq!(&frame[9..36], &[0u8; 27]);
        // 每组 Unit[0] 都是蓝色
        for led in 0..LED_GROUPS {
            let off = 6 + led * 30;
            assert_eq!(&frame[off..off + 3], &[0x00, 0x00, 0xFF], "led {led}");
        }
        // 第一个 0x47 帧：payload = [00] + 10B（00 00 FF 00 00 00 00 00 00 00）
        let frames = upload_frames(&settings);
        assert_eq!(frames.len(), 2 + RGB_FRAME_LEN.div_ceil(CHUNK_LEN));
        assert_eq!(frames[0], vec![0x5A, 0xA5, 0x41, 0x02, 0x43]);
        assert_eq!(
            frames[1],
            vec![0x5A, 0xA5, 0x47, 0x0D, 0x00, 0x00, 0x02, 0x00, 0x00, 0x0F, 0x64, 0x00, 0x00, 0xFF, 0x00, 0xC8]
        );
        assert_eq!(
            *frames.get(frames.len() - 2).unwrap(),
            vec![0x5A, 0xA5, 0x47, 0x0D, 0x1E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x72]
        );
        assert_eq!(*frames.last().unwrap(), vec![0x5A, 0xA5, 0x43, 0x02, 0x45]);
    }

    #[test]
    fn breathe_frame_has_black_then_color() {
        let settings = LightSettings {
            mode: RgbMode::Breathe,
            color: Rgb::new(0, 0, 255),
            brightness: 100,
        };
        let frame = build_config_frame(&settings);
        assert_eq!(&frame[..6], &[0x00, 0x02, 0x00, 0x01, 0x0A, 0x64]);
        // Unit[0] 黑、Unit[1] 蓝
        assert_eq!(&frame[6..9], &[0x00, 0x00, 0x00]);
        assert_eq!(&frame[9..12], &[0x00, 0x00, 0xFF]);
    }

    #[test]
    fn brightness_goes_into_header() {
        let settings = LightSettings {
            mode: RgbMode::Pure,
            color: Rgb::new(255, 0, 0),
            brightness: 40,
        };
        let frame = build_config_frame(&settings);
        assert_eq!(frame[5], 40);
        assert_eq!(&frame[6..9], &[0xFF, 0x00, 0x00]);
    }

    #[test]
    fn chunk_count_is_31_for_306_bytes() {
        let settings = LightSettings::default();
        let frames = upload_frames(&settings);
        assert_eq!(frames.len(), 33); // 0x41 + 31×0x47 + 0x43
        // 最后一块的 order = 30，且尾部补零
        let last = &frames[frames.len() - 2];
        assert_eq!(last[4], 30);
    }
}
