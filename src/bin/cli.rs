//! bs1ctl 命令行入口：只读采样 / 协议诊断 / 智能转速验证。

use std::process::ExitCode;

use bs1ctl_core::{device, rpm_test, sensors, smart};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut act = false;
    let mut command: Option<&str> = None;
    let mut smart_seconds: u64 = 20;
    let mut rpm_value: u16 = 1300;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--probe" => command = Some("probe"),
            "--selftest" => {
                command = Some("probe");
                act = true;
            }
            "--smart" => command = Some("smart"),
            "--rpm" => {
                command = Some("rpm");
                if let Some(v) = iter.next() {
                    rpm_value = v.parse().unwrap_or(1300).min(6000);
                }
            }
            "--seconds" => {
                if let Some(v) = iter.next() {
                    smart_seconds = v.parse().unwrap_or(20).clamp(5, 600);
                }
            }
            "--samples" => {
                let count: usize = iter.next().and_then(|v| v.parse().ok()).unwrap_or(5).clamp(1, 100);
                let mut s = sensors::Sensors::new();
                for _ in 0..count {
                    let r = s.poll();
                    println!(
                        "CPU={} GPU={}",
                        sensors::fmt_temp(r.cpu_c),
                        sensors::fmt_temp(r.gpu_c)
                    );
                    std::thread::sleep(smart::SAMPLE_INTERVAL);
                }
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("未知参数: {other}\n用法:\n  bs1ctl --samples [N]         只读采样 N 次温度\n  bs1ctl --probe [--selftest]   连接 BS1 并诊断协议链路（selftest 会写设备）\n  bs1ctl --smart [--seconds N]  连接 BS1 运行智能转速曲线验证\n  bs1ctl --rpm N                实验：实时模式下发指定 RPM，观察设备回报");
                return ExitCode::from(2);
            }
        }
    }

    match command.unwrap_or("") {
        "probe" => ExitCode::from(device::probe(act) as u8),
        "smart" => ExitCode::from(device::smart_cli(smart_seconds) as u8),
        "rpm" => ExitCode::from(rpm_test::rpm_cli(rpm_value) as u8),
        _ => {
            eprintln!("用法:\n  bs1ctl --samples [N]\n  bs1ctl --probe [--selftest]\n  bs1ctl --smart [--seconds N]");
            ExitCode::from(2)
        }
    }
}
