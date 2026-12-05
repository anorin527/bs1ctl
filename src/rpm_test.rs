//! 低转速实验：连接 BS1 → 0x23 进入实时 → 0x21 指定 RPM → 打印设备回报 → 恢复静音挡。

use std::time::{Duration, Instant};

use crate::protocol::{self, Gear};
use crate::transport::{self, ReadResult};

const MODE_SWITCH_DELAY: Duration = Duration::from_millis(50);
const READ_TIMEOUT: Duration = Duration::from_millis(120);

/// 实验：下发指定 RPM，观察设备是接受、钳制还是忽略。
pub fn rpm_cli(rpm: u16) -> i32 {
    let mut log = String::new();
    let mut say = |msg: String| {
        println!("{msg}");
        log.push_str(&msg);
        log.push('\n');
    };

    say(format!("目标 RPM = {rpm}"));
    let mut t = match transport::try_connect() {
        Ok(t) => t,
        Err(e) => {
            say(format!("连接失败: {e}"));
            let _ = std::fs::write(std::env::temp_dir().join("bs1ctl-rpm.log"), &log);
            return 1;
        }
    };
    say(format!("已连接: {}", t.device_label()));

    // 查询一次现状，然后进入实时模式下发目标。
    let _ = t.write_frame(&protocol::cmd_query_rpm_state());
    let _ = t.write_frame(&protocol::cmd_enter_realtime());
    std::thread::sleep(MODE_SWITCH_DELAY);
    let _ = t.write_frame(&protocol::cmd_set_realtime_rpm(rpm));
    say(format!(
        "发送: 0x23 进入实时 + 0x21 {}",
        hex(&protocol::cmd_set_realtime_rpm(rpm))
    ));

    let hold_ms: u64 = std::env::var("BS1CTL_RPM_HOLD_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2500);
    let deadline = Instant::now() + Duration::from_millis(hold_ms);
    let mut reports = 0u32;
    while Instant::now() < deadline {
        match t.read_frame(READ_TIMEOUT) {
            ReadResult::Frame(frame) if frame.checksum_ok => match frame.command {
                protocol::CMD_STATUS_NOTIFY => {
                    if let Some(status) = protocol::Status::parse(&frame.payload) {
                        reports += 1;
                        say(format!(
                            "0xEF 状态: 当前 {} RPM / 目标 {} RPM / 实时={} / gear_byte=0x{:02X}",
                            status.current_rpm,
                            status.target_rpm,
                            status.realtime(),
                            status.gear_byte
                        ));
                    }
                }
                protocol::CMD_QUERY_RPM_STATE => {
                    if frame.payload.len() >= 4 {
                        let cur = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
                        let tgt = u16::from_le_bytes([frame.payload[2], frame.payload[3]]);
                        reports += 1;
                        say(format!("0x22 回包: 当前 {cur} RPM / 目标 {tgt} RPM"));
                    }
                }
                _ => {}
            },
            ReadResult::Closed => {
                say("链路已断开".to_string());
                break;
            }
            _ => {}
        }
    }
    say(format!("共收到 {reports} 条转速回报"));

    // 恢复静音挡，避免停在实验转速。
    let _ = t.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet));
    say("已发送恢复命令: 静音挡 1300 RPM".to_string());
    t.close();
    let _ = std::fs::write(std::env::temp_dir().join("bs1ctl-rpm.log"), &log);
    0
}

fn hex(frame: &[u8]) -> String {
    frame
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}
