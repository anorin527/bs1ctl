//! 设备工作线程：连接/重连、收发帧、保活、执行前端请求、温度采样与智能调速。

use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{AppConfig, LastMode};
use crate::protocol::{self, Gear};
use crate::sensors::Sensors;
use crate::smart::{SmartConfig, SmartController, APPLY_INTERVAL, SAMPLE_INTERVAL};
use crate::state::{ConnKind, Request, Shared};
use crate::transport::{self, ReadResult, Transport};

/// 实时模式切换后给固件的消化时间。
const MODE_SWITCH_DELAY: Duration = Duration::from_millis(50);
/// 保活间隔。
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);
/// 读超时（同时决定请求处理与保活的响应粒度）。
const READ_TIMEOUT: Duration = Duration::from_millis(120);
/// 断开后重连间隔。
const RECONNECT_DELAY: Duration = Duration::from_millis(1500);
/// 连接失败后的重试间隔。
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(2);

pub struct WorkerHandle {
    pub requests: Sender<Request>,
    pub join: thread::JoinHandle<()>,
}

pub fn spawn(shared: Arc<Shared>, cfg: Arc<Mutex<AppConfig>>) -> WorkerHandle {
    let (tx, rx) = std::sync::mpsc::channel();
    let join = thread::Builder::new()
        .name("bs1-device".into())
        .spawn(move || run(shared, cfg, rx))
        .expect("spawn device worker");
    WorkerHandle { requests: tx, join }
}

fn run(shared: Arc<Shared>, cfg: Arc<Mutex<AppConfig>>, rx: Receiver<Request>) {
    let mut transport: Option<Box<dyn Transport>> = None;
    let mut last_status: Option<protocol::Status> = None;
    let mut hb_index: u32 = 0;
    let mut last_keepalive = Instant::now();
    let mut apply_last_mode = true;
    let mut mode_applied = false;
    let mut first_connect_attempt = true;
    let mut sensors = Sensors::new();
    let mut smart = SmartController::new();
    // 启动后立刻采样一次温度，界面不必等到第一个 2 秒周期。
    let mut last_sensor_poll = Instant::now() - SAMPLE_INTERVAL;
    let mut smart_user_disabled = false;

    loop {
        if shared.is_shutting_down() {
            break;
        }

        // 1) 处理前端请求
        let mut stopped = false;
        for req in rx.try_iter() {
            match req {
                Request::Shutdown => {
                    stopped = true;
                    break;
                }
                Request::Reconnect => {
                    // 用户主动重连：丢弃当前链路，立刻重新扫描/连接。
                    if let Some(mut t) = transport.take() {
                        t.close();
                    }
                    {
                        let mut st = shared.lock();
                        st.conn = ConnKind::Off;
                        st.frames_received = 0;
                        st.last_error.clear();
                    }
                    first_connect_attempt = true;
                }
                Request::SetSmart(on) => {
                    smart_user_disabled = !on;
                    if let Ok(mut c) = cfg.lock() {
                        c.smart_enabled = on;
                        c.save();
                    }
                    {
                        let mut st = shared.lock();
                        st.smart_enabled = on;
                        st.smart_target_rpm = 0;
                        if !on {
                            st.smart_available = sensors.available();
                        }
                    }
                    smart.reset();
                    if on && !sensors.available() {
                        shared.set_error("智能控制不可用：未检测到温度传感器（ACPI 热区 / NVML）");
                    } else if on {
                        shared.clear_error();
                    }
                }
                req => {
                    // 手动调挡位/转速会退出智能控制，避免两个控制源打架。
                    if matches!(req, Request::SetGear(_) | Request::SetRealtimeRpm(_)) {
                        let was_smart = shared.lock().smart_enabled;
                        if was_smart {
                            if let Ok(mut c) = cfg.lock() {
                                c.smart_enabled = false;
                                c.save();
                            }
                            shared.lock().smart_enabled = false;
                            shared.lock().smart_target_rpm = 0;
                            smart.reset();
                        }
                    }
                    if transport.is_none() {
                        remember_request(&cfg, req);
                        continue;
                    }
                    let t = transport.as_mut().unwrap();
                    match execute(t, req) {
                        Ok(()) => {
                            shared.clear_error();
                            last_keepalive = Instant::now();
                            if let Request::SetGear(_) | Request::SetRealtimeRpm(_) = req {
                                if let Some(s) = last_status.as_mut() {
                                    match req {
                                        Request::SetGear(_) => s.mode &= !0x01,
                                        Request::SetRealtimeRpm(_) => s.mode |= 0x01,
                                        _ => {}
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            shared.set_error(e);
                        }
                    }
                }
            }
        }
        if stopped {
            break;
        }

        // 2) 确保连接
        if transport.is_none() {
            if !first_connect_attempt {
                thread::sleep(RECONNECT_DELAY);
            }
            first_connect_attempt = false;
            if shared.is_shutting_down() {
                break;
            }
            shared.set_conn(ConnKind::Connecting);
            match transport::try_connect() {
                Ok(mut t) => {
                    let kind = t.kind();
                    let label = t.device_label();
                    let smart_enabled = cfg.lock().map(|c| c.smart_enabled).unwrap_or(false);
                    {
                        let mut st = shared.lock();
                        st.conn = kind;
                        st.device = label;
                        st.last_error.clear();
                        st.frames_received = 0;
                        st.smart_enabled = smart_enabled;
                        st.smart_target_rpm = 0;
                        st.smart_available = sensors.available();
                    }
                    let _ = t.write_frame(&protocol::cmd_query_rgb_status());
                    let _ = t.write_frame(&protocol::cmd_query_rpm_state());
                    let _ = t.write_frame(&protocol::cmd_query_gear_table());
                    let _ = t.write_frame(&protocol::cmd_query_firmware());
                    let _ = t.write_frame(&protocol::cmd_query_work_mode());
                    last_status = None;
                    mode_applied = false;
                    // 智能模式优先于"恢复上次挡位"。
                    apply_last_mode = !smart_enabled
                        && cfg.lock().map(|c| c.last_mode.is_some()).unwrap_or(false);
                    smart.reset();
                    last_keepalive = Instant::now();
                    transport = Some(t);
                }
                Err(e) => {
                    shared.set_conn(ConnKind::Off);
                    shared.set_error(e);
                    thread::sleep(CONNECT_RETRY_DELAY);
                    continue;
                }
            }
        }

        // 3) 读帧
        let Some(t) = transport.as_mut() else { continue };
        match t.read_frame(READ_TIMEOUT) {
            ReadResult::Frame(frame) => {
                if frame.checksum_ok {
                    handle_frame(&shared, t.kind(), &frame, &mut last_status);
                    if apply_last_mode && !mode_applied && last_status.is_some() {
                        mode_applied = true;
                        if let Ok(cfg) = cfg.lock() {
                            if let Some(mode) = cfg.last_mode {
                                let _ = apply_last_mode_now(t, mode, &shared, &mut last_status);
                            }
                        }
                    }
                }
            }
            ReadResult::Timeout => {}
            ReadResult::Closed => {
                t.close();
                transport = None;
                {
                    let mut st = shared.lock();
                    st.conn = ConnKind::Off;
                    st.current_rpm = 0;
                    st.frames_received = 0;
                }
                shared.set_error("连接已断开，正在重连…");
                continue;
            }
        }

        // 4) 温度采样 + 智能调速
        if last_sensor_poll.elapsed() >= SAMPLE_INTERVAL {
            last_sensor_poll = Instant::now();
            let reading = sensors.poll();
            let smart_enabled = {
                let mut st = shared.lock();
                st.cpu_temp_c = reading.cpu_c;
                st.gpu_temp_c = reading.gpu_c;
                st.smart_available = sensors.available();
                st.smart_enabled
            };
            if smart_enabled {
                if let Some(t) = transport.as_mut() {
                    apply_smart_tick(
                        t,
                        &shared,
                        &mut last_status,
                        &mut smart,
                        &cfg,
                        reading.effective(),
                        sensor_error(reading),
                        &mut last_keepalive,
                    );
                }
            }
        }

        // 5) 保活
        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            last_keepalive = Instant::now();
            let realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
            let frame = protocol::keepalive_frame(realtime, hb_index);
            hb_index = hb_index.wrapping_add(1);
            if let Some(t) = transport.as_mut() {
                if t.write_frame(&frame).is_err() {
                    // 保活写失败：让下一轮读来判断链路状态。
                    last_keepalive = Instant::now() - KEEPALIVE_INTERVAL;
                }
            }
        }
    }

    if let Some(mut t) = transport.take() {
        t.close();
    }
    shared.set_conn(ConnKind::Off);
    let _ = smart_user_disabled;
}

fn sensor_error(reading: crate::sensors::TempReading) -> Option<&'static str> {
    if reading.effective().is_none() {
        Some("智能控制：温度传感器暂时没有读数")
    } else {
        None
    }
}

/// 一个智能控制周期：温度 → 曲线 → （必要时进入实时模式）→ 0x21。
fn apply_smart_tick(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    last_status: &mut Option<protocol::Status>,
    smart: &mut SmartController,
    cfg: &Arc<Mutex<AppConfig>>,
    temp_c: Option<f32>,
    temp_error: Option<&'static str>,
    last_keepalive: &mut Instant,
) {
    if temp_c.is_none() {
        if let Some(msg) = temp_error {
            shared.set_error(msg);
        }
        return;
    }
    let smart_cfg = build_smart_config(cfg);
    let now = Instant::now();
    let Some(target) = smart.update(temp_c, &smart_cfg, now) else {
        // 没到下发条件时，仍然把曲线目标显示到界面。
        let filtered = smart.filtered_temp().unwrap_or(0.0);
        let shown = crate::smart::interpolate(&smart_cfg.curve, filtered)
            .clamp(smart_cfg.min_rpm, smart_cfg.max_rpm);
        shared.lock().smart_target_rpm = shown;
        return;
    };

    // 确保处于实时模式（0x23），否则 0x21 不会生效。
    let realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
    if !realtime {
        if let Err(e) = t.write_frame(&protocol::cmd_enter_realtime()) {
            shared.set_error(format!("智能控制进入实时模式失败: {e}"));
            return;
        }
        thread::sleep(MODE_SWITCH_DELAY);
        if let Some(s) = last_status.as_mut() {
            s.mode |= 0x01;
        }
    }
    match t.write_frame(&protocol::cmd_set_realtime_rpm(target)) {
        Ok(()) => {
            *last_keepalive = Instant::now();
            if let Some(s) = last_status.as_mut() {
                s.mode |= 0x01;
                s.target_rpm = target;
            }
            let mut st = shared.lock();
            st.target_rpm = target;
            st.realtime = true;
            st.gear = None;
            st.smart_target_rpm = target;
            st.last_error.clear();
            drop(st);
            // 固件需要时间响应，避免下一周期立刻再写。
            let _ = APPLY_INTERVAL;
        }
        Err(e) => {
            shared.set_error(format!("智能控制设置转速失败: {e}"));
            smart.note_target(0);
        }
    }
}

fn build_smart_config(cfg: &Arc<Mutex<AppConfig>>) -> SmartConfig {
    let mut sc = SmartConfig::default();
    if let Ok(c) = cfg.lock() {
        sc.enabled = c.smart_enabled;
        if let Some(curve) = &c.smart_curve {
            sc.curve = curve.clone();
        }
    }
    sc
}

/// 未连接时把用户意图记进配置，等连上后应用。
fn remember_request(cfg: &Arc<Mutex<AppConfig>>, req: Request) {
    let Ok(mut cfg) = cfg.lock() else { return };
    match req {
        Request::SetGear(g) => cfg.last_mode = Some(LastMode::Gear(g)),
        Request::SetRealtimeRpm(rpm) => cfg.last_mode = Some(LastMode::Realtime(rpm)),
        Request::SetPowerOnStart(on) => cfg.power_on_start = on,
        _ => {}
    }
    cfg.save();
}

fn execute(t: &mut Box<dyn Transport>, req: Request) -> Result<(), String> {
    match req {
        Request::SetGear(gear) => t.write_frame(&protocol::cmd_set_fixed_gear(gear)),
        Request::SetRealtimeRpm(rpm) => {
            // 0x23 进入实时模式，固件需要约 50ms 消化，随后 0x21 才生效。
            t.write_frame(&protocol::cmd_enter_realtime())?;
            thread::sleep(MODE_SWITCH_DELAY);
            t.write_frame(&protocol::cmd_set_realtime_rpm(rpm))
        }
        Request::SetRgb(on) => t.write_frame(&protocol::cmd_set_rgb_enable(on)),
        Request::SetPowerOnStart(on) => t.write_frame(&protocol::cmd_set_power_on_start(on)),
        // SetSmart 在主循环里处理，不走设备写入。
        Request::SetSmart(_) | Request::Reconnect | Request::Shutdown => Ok(()),
    }
}

fn apply_last_mode_now(
    t: &mut Box<dyn Transport>,
    mode: LastMode,
    shared: &Arc<Shared>,
    last_status: &mut Option<protocol::Status>,
) -> Result<(), String> {
    let result = match mode {
        LastMode::Gear(g) => t.write_frame(&protocol::cmd_set_fixed_gear(g)),
        LastMode::Realtime(rpm) => {
            t.write_frame(&protocol::cmd_enter_realtime())?;
            thread::sleep(MODE_SWITCH_DELAY);
            let r = t.write_frame(&protocol::cmd_set_realtime_rpm(rpm));
            if r.is_ok() {
                if let Some(s) = last_status.as_mut() {
                    s.mode |= 0x01;
                }
            }
            r
        }
    };
    if let Err(e) = &result {
        shared.set_error(format!("恢复上次设置失败: {e}"));
    }
    result
}

fn handle_frame(
    shared: &Arc<Shared>,
    kind: ConnKind,
    frame: &protocol::Frame,
    last_status: &mut Option<protocol::Status>,
) {
    let mut st = shared.lock();
    st.frames_received = st.frames_received.saturating_add(1);
    match frame.command {
        protocol::CMD_STATUS_NOTIFY => {
            if let Some(status) = protocol::Status::parse(&frame.payload) {
                *last_status = Some(status);
                st.realtime = status.realtime();
                st.current_rpm = status.current_rpm;
                st.target_rpm = status.target_rpm;
                st.smart_start_stop = status.smart_start_stop();
                st.gear = match kind {
                    ConnKind::Ble => status.selected_gear_ble(),
                    _ => status.selected_gear_hid(),
                };
                if st.realtime {
                    st.gear = None;
                }
            }
        }
        protocol::CMD_QUERY_RGB_STATUS => {
            if let Some(&v) = frame.payload.first() {
                st.rgb_on = v != 0;
            }
        }
        protocol::CMD_QUERY_FIRMWARE => {
            let p = &frame.payload;
            if p.len() >= 4 {
                st.firmware = format!("{}.{}.{}.{}", p[0], p[1], p[2], p[3]);
            }
        }
        protocol::CMD_QUERY_RPM_STATE => {
            let p = &frame.payload;
            if p.len() >= 4 {
                st.current_rpm = u16::from_le_bytes([p[0], p[1]]);
                st.target_rpm = u16::from_le_bytes([p[2], p[3]]);
            }
        }
        protocol::CMD_QUERY_GEAR_RPM_TABLE => {
            let p = &frame.payload;
            if p.len() >= 8 {
                let mut table = [0u16; 4];
                for (i, slot) in table.iter_mut().enumerate() {
                    *slot = u16::from_le_bytes([p[i * 2], p[i * 2 + 1]]);
                }
                st.gear_table = table;
            }
        }
        protocol::CMD_QUERY_WORK_MODE => {
            if let Some(&state) = frame.payload.first() {
                if state == 5 {
                    st.realtime = true;
                    st.gear = None;
                } else if (1..=4).contains(&state) {
                    st.realtime = false;
                    st.gear = Gear::from_index(state);
                }
            }
        }
        _ => {}
    }
}

fn hex(frame: &[u8]) -> String {
    frame.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

fn describe(frame: &protocol::Frame) -> String {
    let body = format!(
        "cmd=0x{:02X} payload=[{}]",
        frame.command,
        hex(&frame.payload)
    );
    match frame.command {
        protocol::CMD_STATUS_NOTIFY => match protocol::Status::parse(&frame.payload) {
            Some(s) => format!(
                "{body} 状态: 当前 {} RPM / 目标 {} RPM / 实时={} / 挡位字节=0x{:02X}",
                s.current_rpm,
                s.target_rpm,
                s.realtime(),
                s.gear_byte
            ),
            None => format!("{body} 状态帧解析失败"),
        },
        protocol::CMD_QUERY_FIRMWARE => {
            let p = &frame.payload;
            if p.len() >= 4 {
                format!("{body} 固件: {}.{}.{}.{}", p[0], p[1], p[2], p[3])
            } else {
                body
            }
        }
        protocol::CMD_QUERY_RPM_STATE => {
            let p = &frame.payload;
            if p.len() >= 4 {
                format!(
                    "{body} 当前 {} RPM / 目标 {} RPM",
                    u16::from_le_bytes([p[0], p[1]]),
                    u16::from_le_bytes([p[2], p[3]])
                )
            } else {
                body
            }
        }
        protocol::CMD_QUERY_GEAR_RPM_TABLE => {
            let p = &frame.payload;
            if p.len() >= 8 {
                let table: Vec<u16> = (0..4)
                    .map(|i| u16::from_le_bytes([p[i * 2], p[i * 2 + 1]]))
                    .collect();
                format!("{body} 四挡转速表: {table:?}")
            } else {
                body
            }
        }
        _ => body,
    }
}

fn flush_log(path: &std::path::Path, lines: &[String]) {
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

fn push_log(path: &std::path::Path, log: &mut Vec<String>, text: String) {
    log.push(text);
    flush_log(path, log);
}

fn probe_read(
    t: &mut Box<dyn Transport>,
    duration: Duration,
    log: &mut Vec<String>,
    path: &std::path::Path,
) -> bool {
    let deadline = Instant::now() + duration;
    let mut frames = 0;
    let mut alive = true;
    while Instant::now() < deadline {
        match t.read_frame(Duration::from_millis(300)) {
            ReadResult::Frame(frame) => {
                frames += 1;
                push_log(path, log, format!("  收到 {}", describe(&frame)));
            }
            ReadResult::Timeout => {}
            ReadResult::Closed => {
                push_log(path, log, "  链路已断开".to_string());
                alive = false;
                break;
            }
        }
        if frames >= 60 {
            break;
        }
    }
    alive
}

/// 命令行诊断入口：`--probe` 只读探测；`--selftest` 额外做写入验证。
pub fn probe(actuate: bool) -> i32 {
    let path = std::env::temp_dir().join("bs1ctl-probe.log");
    let mut log: Vec<String> = Vec::new();

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let done = Arc::clone(&done);
        let path = path.clone();
        let _ = thread::Builder::new().name("bs1-probe-watchdog".into()).spawn(move || {
            for _ in 0..60 {
                thread::sleep(Duration::from_secs(2));
                if done.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
            }
            let mut text = std::fs::read_to_string(&path).unwrap_or_default();
            text.push_str("看门狗：诊断超过 120s 仍未结束，强制退出（大概率卡在连接或异步等待）\n");
            let _ = std::fs::write(&path, text);
            std::process::exit(3);
        });
    }

    macro_rules! put {
        ($($arg:tt)*) => {{ push_log(&path, &mut log, format!($($arg)*)); }};
    }

    put!("bs1ctl 诊断开始（写入测试={actuate}）");

    let mut sensors = Sensors::new();
    let reading = sensors.poll();
    put!(
        "温度传感器: CPU={} GPU={} 可用={}",
        crate::sensors::fmt_temp(reading.cpu_c),
        crate::sensors::fmt_temp(reading.gpu_c),
        sensors.available()
    );

    let mut transport: Option<Box<dyn Transport>> = None;
    match crate::hid::connect() {
        Ok(t) => {
            put!("USB HID 连接成功: {}", t.device_label());
            transport = Some(t);
        }
        Err(e) => put!("USB HID 连接失败: {e}"),
    }
    if transport.is_none() {
        put!("开始蓝牙 BLE 连接（扫描最长约 8s）…");
        match crate::ble::connect() {
            Ok(t) => {
                put!("蓝牙 BLE 连接成功: {}", t.device_label());
                transport = Some(t);
            }
            Err(e) => put!("蓝牙 BLE 连接失败: {e}"),
        }
    }

    let mut code = 1;
    if let Some(mut t) = transport {
        code = 0;
        put!("传输方式: {:?}", t.kind());
        for (name, frame) in [
            ("查询固件版本", protocol::cmd_query_firmware()),
            ("查询灯光状态", protocol::cmd_query_rgb_status()),
            ("查询转速", protocol::cmd_query_rpm_state()),
            ("查询四挡表", protocol::cmd_query_gear_table()),
            ("查询工作模式", protocol::cmd_query_work_mode()),
        ] {
            match t.write_frame(&frame) {
                Ok(()) => put!("发送 {name}: [{}]", hex(&frame)),
                Err(e) => {
                    put!("发送 {name} 失败: {e}");
                    code = 2;
                }
            }
        }
        probe_read(&mut t, Duration::from_secs(2), &mut log, &path);

        if actuate {
            put!("—— 写入测试：固定挡位 静音 ——");
            if let Err(e) = t.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet)) {
                put!("  写入失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(900), &mut log, &path);

            put!("—— 写入测试：实时转速 2200 RPM ——");
            if let Err(e) = t.write_frame(&protocol::cmd_enter_realtime()) {
                put!("  进入实时模式失败: {e}");
            }
            thread::sleep(MODE_SWITCH_DELAY);
            if let Err(e) = t.write_frame(&protocol::cmd_set_realtime_rpm(2200)) {
                put!("  设置转速失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(1200), &mut log, &path);

            put!("—— 写入测试：灯光关 → 开 ——");
            if let Err(e) = t.write_frame(&protocol::cmd_set_rgb_enable(false)) {
                put!("  关灯失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(600), &mut log, &path);
            if let Err(e) = t.write_frame(&protocol::cmd_set_rgb_enable(true)) {
                put!("  开灯失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(600), &mut log, &path);

            put!("—— 写入测试：通电自启 开 → 关 ——");
            if let Err(e) = t.write_frame(&protocol::cmd_set_power_on_start(true)) {
                put!("  开自启失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(500), &mut log, &path);
            if let Err(e) = t.write_frame(&protocol::cmd_set_power_on_start(false)) {
                put!("  关自启失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(500), &mut log, &path);

            put!("—— 复原：固定挡位 静音 ——");
            if let Err(e) = t.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet)) {
                put!("  复原失败: {e}");
            }
            probe_read(&mut t, Duration::from_millis(800), &mut log, &path);
        }

        t.close();
        put!("链路已关闭");
    }

    done.store(true, std::sync::atomic::Ordering::SeqCst);
    flush_log(&path, &log);
    code
}

/// 无界面智能调速验证：连接设备，开启智能控制，运行 `seconds` 秒后恢复静音挡。
/// 结果同时写入 `%TEMP%\bs1ctl-smart.log` 与控制台。
pub fn smart_cli(seconds: u64) -> i32 {
    let path = std::env::temp_dir().join("bs1ctl-smart.log");
    let mut log: Vec<String> = Vec::new();
    macro_rules! put {
        ($($arg:tt)*) => {{
            let line = format!($($arg)*);
            println!("{line}");
            push_log(&path, &mut log, line);
        }};
    }

    put!("bs1ctl 智能转速验证开始（{seconds}s）");
    let mut sensors = Sensors::new();
    if !sensors.available() {
        put!("温度传感器不可用，无法验证智能控制");
        return 1;
    }

    let mut transport = match crate::hid::connect().or_else(|_| crate::ble::connect()) {
        Ok(t) => t,
        Err(e) => {
            put!("连接失败: {e}");
            return 2;
        }
    };
    put!("已连接: {}", transport.device_label());

    let mut smart = SmartController::new();
    // 使用用户保存的曲线；没有保存过则用默认曲线。
    let app_cfg = crate::config::AppConfig::load();
    let mut cfg = SmartConfig::default();
    cfg.enabled = true;
    if let Some(curve) = app_cfg.smart_curve {
        cfg.curve = curve;
    }
    let mut last_status: Option<protocol::Status> = None;
    let mut last_keepalive = Instant::now();
    let started = Instant::now();
    let mut frames = 0u32;
    let mut tick: u32 = 0;

    while started.elapsed() < Duration::from_secs(seconds) {
        // 读一下设备推送，维持保活
        for _ in 0..8 {
            match transport.read_frame(Duration::from_millis(120)) {
                ReadResult::Frame(frame) => {
                    frames += 1;
                    if frame.checksum_ok && frame.command == protocol::CMD_STATUS_NOTIFY {
                        if let Some(s) = protocol::Status::parse(&frame.payload) {
                            last_status = Some(s);
                        }
                    }
                }
                ReadResult::Timeout => {}
                ReadResult::Closed => {
                    put!("链路断开，退出");
                    let _ = transport.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet));
                    return 3;
                }
            }
            if tick % 2 == 0 && last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
                last_keepalive = Instant::now();
                let _ = transport
                    .write_frame(&protocol::keepalive_frame(last_status.map(|s| s.realtime()).unwrap_or(false), tick));
            }
        }
        tick += 1;

        let reading = sensors.poll();
        println!(
            "CPU={} GPU={}",
            crate::sensors::fmt_temp(reading.cpu_c),
            crate::sensors::fmt_temp(reading.gpu_c)
        );
        let now = Instant::now();
        if let Some(target) = smart.update(reading.effective(), &cfg, now) {
            let realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
            if !realtime {
                let _ = transport.write_frame(&protocol::cmd_enter_realtime());
                thread::sleep(MODE_SWITCH_DELAY);
                if let Some(s) = last_status.as_mut() {
                    s.mode |= 0x01;
                }
            }
            match transport.write_frame(&protocol::cmd_set_realtime_rpm(target)) {
                Ok(()) => put!(
                    "温度 {} → 目标 {} RPM（平滑 {:?}）",
                    crate::sensors::fmt_temp(reading.effective()),
                    target,
                    smart.filtered_temp()
                ),
                Err(e) => put!("设置转速失败: {e}"),
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    let _ = transport.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet));
    let _ = transport.write_frame(&protocol::cmd_set_rgb_enable(true));
    transport.close();
    put!(
        "结束：收到 {} 帧，已恢复静音挡。日志 {}",
        frames,
        path.display()
    );
    0
}
