//! 设备工作线程：连接/重连、收发帧、保活、执行前端请求、温度采样与智能调速。

use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{AppConfig, LastMode};
use crate::protocol::{self, Gear};
use crate::rgb::{self, LightSettings, RgbMode};
use crate::sensors::Sensors;
use crate::smart::{self, SmartConfig, SmartController, SAMPLE_INTERVAL, TICK_INTERVAL};
use crate::state::{ConnKind, Request, Shared};
use crate::transport::{self, ReadResult, Transport};

/// 实时模式切换后给固件的消化时间。
const MODE_SWITCH_DELAY: Duration = Duration::from_millis(50);
/// 超频专用灯效（官方 0x44 单字节模式 5）。
const TURBO_LIGHT_MODE: u8 = 5;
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
    let power_on_start = cfg.lock().map(|c| c.power_on_start).unwrap_or_default();
    shared.lock().power_on_start = power_on_start;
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
    // official: 启动时读取设备当前挡位/模式并显示，不强制覆盖。
    let mut apply_last_mode = false;
    let mut mode_applied = false;
    let mut first_connect_attempt = true;
    let mut sensors = Sensors::new();
    let mut smart = SmartController::new();
    let mut smart_light_mode: u8 = 0;
    let mut smart_light_initialized = false;
    let mut rgb_on_before_smart = true;
    // 启动后立刻采样一次温度，界面不必等到第一个采样周期。
    let mut last_sensor_poll = Instant::now() - SAMPLE_INTERVAL;
    // 智能目标微步进：每 TICK_INTERVAL 更新一次，温度沿用最近一次采样。
    let mut last_smart_tick = Instant::now();
    let mut last_reading = crate::sensors::TempReading { cpu_c: None, gpu_c: None };
    let mut smart_user_disabled = false;
    // 当前连接已上传的灯效签名（None = 本次连接还没传过）。
    let mut last_light_sig: Option<u32> = None;
    // 连上后需要在收到第一帧状态时恢复静态灯效。
    let mut light_restore_pending = false;
    // 超频专用灯效是否已下发（超频挡强制灯效）。
    let mut turbo_light = false;

    loop {
        if shared.is_shutting_down() {
            if let Some(t) = transport.as_mut() {
                shutdown_cleanup(t, &shared, &last_status, &cfg, &mut last_light_sig);
            }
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
                    smart_light_mode = 0;
                    smart_light_initialized = false;
                    turbo_light = false;
                    if on && !sensors.available() {
                        shared.set_error("智能控制不可用：未检测到温度传感器（ACPI 热区 / NVML）");
                    } else if on {
                        shared.clear_error();
                    }
                    // 与官方一致：进入/退出智能时立即处理灯光与实时模式。
                    if let Some(t) = transport.as_mut() {
                        if on {
                            rgb_on_before_smart = shared.lock().rgb_on;
                            enter_smart(t, &shared, &last_status);
                        } else {
                            exit_smart(
                                t,
                                &shared,
                                &mut last_status,
                                rgb_on_before_smart,
                                &cfg,
                                &mut last_light_sig,
                            );
                        }
                    }
                }
                Request::SetLight(settings) => {
                    if turbo_light {
                        shared.set_error("超频挡使用超频专用灯效，切换到其他挡位后可调灯光");
                        continue;
                    }
                    if let Ok(mut c) = cfg.lock() {
                        c.light = settings;
                        c.save();
                    }
                    shared.lock().light = settings;
                    if shared.lock().smart_enabled {
                        shared.set_error("智能转速开启时，灯光由固件温控灯效接管");
                        continue;
                    }
                    if let Some(t) = transport.as_mut() {
                        match upload_light(t, &shared, settings, &mut last_light_sig, true) {
                            Ok(()) => shared.clear_error(),
                            Err(e) => shared.set_error(format!("灯光设置失败: {e}")),
                        }
                    }
                    continue;
                }
                Request::SetPowerOnStart(on) => {
                    let Some(t) = transport.as_mut() else {
                        shared.set_error("连接 BS1 后才能设置通电自启");
                        continue;
                    };
                    match set_power_on_start(t.as_mut(), &shared, on) {
                        Ok(()) => {
                            if let Ok(mut c) = cfg.lock() {
                                c.power_on_start = on;
                                c.save();
                            }
                            shared.clear_error();
                            last_keepalive = Instant::now();
                        }
                        Err(e) => shared.set_error(format!("通电自启设置失败: {e}")),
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
                    let req = clamp_request(&shared, req);
                    let power = shared.lock().power_mode;
                    match execute(t, req, power) {
                        Ok(()) => {
                            shared.clear_error();
                            last_keepalive = Instant::now();
                            let leaving_turbo = match req {
                                Request::SetGear(g) => g != Gear::Extreme,
                                Request::SetRealtimeRpm(_) => true,
                                _ => false,
                            };
                            if leaving_turbo && turbo_light {
                                let _ = t.write_frame(&protocol::cmd_set_smart_light(0));
                                turbo_light = false;
                                let light = cfg.lock().map(|c| c.light).unwrap_or_default();
                                let _ = upload_light(t, &shared, light, &mut last_light_sig, true);
                            }
                            if let Request::SetGear(Gear::Extreme) = req {
                                if !turbo_light {
                                    let _ = t.write_frame(&protocol::cmd_set_smart_light(
                                        TURBO_LIGHT_MODE,
                                    ));
                                    let _ = t.write_frame(&protocol::cmd_set_rgb_enable(true));
                                    turbo_light = true;
                                }
                            }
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
            if let Some(t) = transport.as_mut() {
                shutdown_cleanup(t, &shared, &last_status, &cfg, &mut last_light_sig);
            }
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
                    // official: 以设备当前状态为准（智能模式是否恢复只看配置）。
                    apply_last_mode = false;
                    let _ = smart_enabled;
                    smart.reset();
                    smart_light_mode = 0;
                    smart_light_initialized = false;
                    last_light_sig = None;
                    light_restore_pending = true;
                    turbo_light = false;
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
                                if matches!(mode, LastMode::Gear(Gear::Extreme)) {
                                    let _ = t.write_frame(&protocol::cmd_set_smart_light(
                                        TURBO_LIGHT_MODE,
                                    ));
                                    turbo_light = true;
                                }
                            }
                        }
                    }
                    if light_restore_pending && last_status.is_some() {
                        light_restore_pending = false;
                        let (smart_on, gear) = {
                            let st = shared.lock();
                            (st.smart_enabled, st.gear)
                        };
                        if !smart_on {
                            if gear == Some(Gear::Extreme) {
                                // 设备当前就在超频挡：恢复超频专用灯效（不覆盖）。
                                let _ = t.write_frame(&protocol::cmd_set_smart_light(
                                    TURBO_LIGHT_MODE,
                                ));
                                turbo_light = true;
                            } else {
                                let light = cfg.lock().map(|c| c.light).unwrap_or_default();
                                let _ =
                                    upload_light(t, &shared, light, &mut last_light_sig, true);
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

        // 4) 温度采样（500ms）+ 智能调速微步进（100ms）
        if last_sensor_poll.elapsed() >= SAMPLE_INTERVAL {
            last_sensor_poll = Instant::now();
            last_reading = sensors.poll();
            let mut st = shared.lock();
            st.cpu_temp_c = last_reading.cpu_c;
            st.gpu_temp_c = last_reading.gpu_c;
            st.smart_available = sensors.available();
        }
        if last_smart_tick.elapsed() >= TICK_INTERVAL {
            last_smart_tick = Instant::now();
            let smart_enabled = shared.lock().smart_enabled;
            if smart_enabled {
                if let Some(t) = transport.as_mut() {
                    apply_smart_tick(
                        t,
                        &shared,
                        &mut last_status,
                        &mut smart,
                        &cfg,
                        last_reading,
                        sensor_error(last_reading),
                        &mut last_keepalive,
                        &mut smart_light_mode,
                        &mut smart_light_initialized,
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

/// 进入智能模式：与官方一致，先开灯（0x46 01），未处于实时模式时再发 0x23。
fn enter_smart(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    last_status: &Option<protocol::Status>,
) {
    if t.write_frame(&protocol::cmd_set_rgb_enable(true)).is_err() {
        return;
    }
    let realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
    if !realtime && t.write_frame(&protocol::cmd_enter_realtime()).is_ok() {
        thread::sleep(MODE_SWITCH_DELAY);
    }
    let mut st = shared.lock();
    st.realtime = true;
    st.gear = None;
}

/// 程序退出清理（对齐官方 CloseBSServiceAsync）：
/// 若仍处于智能/实时模式，先 0x24 退出实时 → 0x44 00 清智能灯效 → 恢复用户灯效；
/// 只是固定挡位时不发任何命令（设备保持挡位，与官方一致）。
fn shutdown_cleanup(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    last_status: &Option<protocol::Status>,
    cfg: &Arc<Mutex<AppConfig>>,
    last_light_sig: &mut Option<u32>,
) {
    let (smart_on, realtime) = {
        let st = shared.lock();
        (st.smart_enabled, st.realtime)
    };
    let device_realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
    if !(smart_on || realtime || device_realtime) {
        return;
    }
    let _ = t.write_frame(&protocol::cmd_exit_realtime());
    thread::sleep(MODE_SWITCH_DELAY);
    let _ = t.write_frame(&protocol::cmd_set_smart_light(0));
    let light = cfg.lock().map(|c| c.light).unwrap_or_default();
    let _ = upload_light(t, shared, light, last_light_sig, true);
}

/// 退出智能模式：0x24 退出实时 → 0x44 00 复位智能灯效 → 0x46 恢复进入前的灯开关。
fn exit_smart(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    last_status: &mut Option<protocol::Status>,
    rgb_on_before_smart: bool,
    cfg: &Arc<Mutex<AppConfig>>,
    last_light_sig: &mut Option<u32>,
) {
    let _ = t.write_frame(&protocol::cmd_exit_realtime());
    thread::sleep(MODE_SWITCH_DELAY);
    let _ = t.write_frame(&protocol::cmd_set_smart_light(0));
    // 退出智能后恢复用户的自定义灯效（官方 BS1 退出智能时会重传帧）。
    let light = cfg.lock().map(|c| c.light).unwrap_or_default();
    if upload_light(t, shared, light, last_light_sig, true).is_err() {
        let _ = t.write_frame(&protocol::cmd_set_rgb_enable(rgb_on_before_smart));
    }
    if let Some(s) = last_status.as_mut() {
        s.mode &= !0x01;
    }
    let mut st = shared.lock();
    st.realtime = false;
    st.smart_target_rpm = 0;
}

/// 一个智能控制周期（官方 500ms 循环）：
/// 0x23（按 0xEF 判断）→ 0x46 开灯 + 按温度切 0x44 灯效档 → floor 查表 → 0x21（与设备目标去重）。
fn apply_smart_tick(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    last_status: &mut Option<protocol::Status>,
    smart: &mut SmartController,
    cfg: &Arc<Mutex<AppConfig>>,
    reading: crate::sensors::TempReading,
    temp_error: Option<&'static str>,
    last_keepalive: &mut Instant,
    smart_light_mode: &mut u8,
    smart_light_initialized: &mut bool,
) {
    let Some(temp) = reading.effective() else {
        if let Some(msg) = temp_error {
            shared.set_error(msg);
        }
        return;
    };
    // 先取供电（shared），再取配置（cfg）：与 UI 线程保持相同锁顺序，避免死锁。
    let power_max = match shared.try_lock() {
        Some(st) => st.power_mode.max_rpm(),
        None => return,
    };
    let mut smart_cfg = build_smart_config(cfg, power_max);
    smart_cfg.max_rpm = power_max.max(smart_cfg.min_rpm);

    // 1) 实时模式以设备 0xEF 上报为准（官方 FanSpeedPrepareService.CheckAndStart）。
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
        let mut st = shared.lock();
        st.realtime = true;
        st.gear = None;
    }

    // 2) 智能灯效：首次强制开灯并选档，之后仅跨档时发 0x44（与官方 ModeChanged 一致）。
    let cpu = reading.cpu_c.unwrap_or(temp);
    let gpu = reading.gpu_c.unwrap_or(temp);
    let mode = smart::light_mode(cpu, gpu, *smart_light_mode);
    if !*smart_light_initialized {
        let _ = t.write_frame(&protocol::cmd_set_rgb_enable(true));
    }
    if !*smart_light_initialized || mode != *smart_light_mode {
        match t.write_frame(&protocol::cmd_set_smart_light(mode)) {
            Ok(()) => {
                *smart_light_mode = mode;
                *smart_light_initialized = true;
                let mut st = shared.lock();
                st.rgb_on = true;
            }
            Err(e) => {
                shared.set_error(format!("智能灯效设置失败: {e}"));
            }
        }
    }

    // 3) 目标转速：官方 floor 查表，且只在目标与设备当前目标不同时下发。
    let device_target = last_status.map(|s| s.target_rpm).unwrap_or(0);
    let target = match smart.update(Some(temp), &smart_cfg, device_target) {
        Some(target) => target,
        None => {
            let shown = smart::lookup_floor(&smart_cfg.curve, temp)
                .clamp(smart_cfg.min_rpm, smart_cfg.max_rpm);
            shared.lock().smart_target_rpm = shown;
            return;
        }
    };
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
        }
        Err(e) => {
            shared.set_error(format!("智能控制设置转速失败: {e}"));
            smart.note_target(0);
        }
    }
}

fn build_smart_config(cfg: &Arc<Mutex<AppConfig>>, power_max: u16) -> SmartConfig {
    let mut sc = SmartConfig::default();
    if let Ok(c) = cfg.lock() {
        sc.enabled = c.smart_enabled;
        sc.curve = c
            .smart_curve
            .clone()
            .unwrap_or_else(|| crate::smart::default_curve(power_max));
    } else {
        sc.curve = crate::smart::default_curve(power_max);
    }
    sc
}

fn set_power_on_start(t: &mut dyn Transport, shared: &Shared, on: bool) -> Result<(), String> {
    t.write_frame(&protocol::cmd_set_power_on_start(on))?;
    // 固件没有回读命令。界面只显示最近一次发送成功的值。
    shared.lock().power_on_start = on;
    Ok(())
}

/// 未连接时把用户意图记进配置，等连上后应用。
fn remember_request(cfg: &Arc<Mutex<AppConfig>>, req: Request) {
    let Ok(mut cfg) = cfg.lock() else { return };
    match req {
        Request::SetGear(g) => cfg.last_mode = Some(LastMode::Gear(g)),
        Request::SetRealtimeRpm(rpm) => cfg.last_mode = Some(LastMode::Realtime(rpm)),
        Request::SetLight(settings) => cfg.light = settings,
        _ => {}
    }
    cfg.save();
}

fn execute(
    t: &mut Box<dyn Transport>,
    req: Request,
    power: protocol::PowerMode,
) -> Result<(), String> {
    match req {
        Request::SetGear(gear) => set_fixed_gear(t, gear, power),
        Request::SetRealtimeRpm(rpm) => {
            // 0x23 进入实时模式，固件需要约 50ms 消化，随后 0x21 才生效。
            t.write_frame(&protocol::cmd_enter_realtime())?;
            thread::sleep(MODE_SWITCH_DELAY);
            t.write_frame(&protocol::cmd_set_realtime_rpm(rpm))
        }
        Request::SetRgb(on) => t.write_frame(&protocol::cmd_set_rgb_enable(on)),
        // SetLight 在主循环里处理（需要上传整帧 + 去重）。
        Request::SetLight(_) => Ok(()),
        // 这些请求由主循环单独处理。
        Request::SetPowerOnStart(_) | Request::SetSmart(_) | Request::Reconnect | Request::Shutdown => {
            Ok(())
        }
    }
}

/// 固定挡位的 RPM 槽位值（官方 BS1：静音 1300 / 标准 2100 / 强劲 2800 / 超频 = 当前供电上限 3000）。
///
/// 超频挡需要 9V/20V 快充；设备槽位 4 默认可能是 2700，官方选超频会写 3000，
/// 所以选超频时先用 0x26 把第 4 槽改成当前供电上限，再 0x08 04 选中它。
fn gear_slot_rpm(gear: Gear, power: protocol::PowerMode) -> u16 {
    match gear {
        Gear::Quiet => 1300,
        Gear::Standard => 2100,
        Gear::Performance => 2800,
        Gear::Extreme => power.max_rpm(),
    }
}

fn set_fixed_gear(
    t: &mut Box<dyn Transport>,
    gear: Gear,
    power: protocol::PowerMode,
) -> Result<(), String> {
    if gear == Gear::Extreme {
        if !power.turbo_allowed() {
            return Err("超频挡需要 9V/20V 快充供电（官方要求 18W 以上充电器）".to_string());
        }
        // 0x26：(挡位索引 3, RPM) —— 写入第 4 槽并选中它。
        let rpm = gear_slot_rpm(gear, power);
        t.write_frame(&protocol::cmd_set_gear_rpm(3, rpm))?;
        thread::sleep(MODE_SWITCH_DELAY);
        // 再显式选中第 4 挡，保证 0xEF 上报挡位一致。
        return t.write_frame(&protocol::cmd_set_fixed_gear(gear));
    }
    t.write_frame(&protocol::cmd_set_fixed_gear(gear))
}

/// 把手动实时转速钳制到当前供电允许的范围（官方 BS1：5V 上限 2700，9V/20V 上限 3000）。
fn clamp_rpm(power: &protocol::PowerMode, rpm: u16) -> u16 {
    let max = power.max_rpm();
    rpm.clamp(smart::DEFAULT_MIN_RPM, max)
}

/// 上传自定义灯效：0x41 → 0x47×31 → 0x43，然后按模式开/关灯。
///
/// - `force=false` 时按设置签名去重（固件每次提交都会擦写 flash，避免重复上传）；
/// - 模式为「关闭」时只发 0x46 00，不上传帧。
fn upload_light(
    t: &mut Box<dyn Transport>,
    shared: &Arc<Shared>,
    settings: LightSettings,
    last_sig: &mut Option<u32>,
    force: bool,
) -> Result<(), String> {
    let sig = settings.signature();
    if !force && *last_sig == Some(sig) {
        return Ok(());
    }
    if settings.mode == RgbMode::Stop {
        t.write_frame(&protocol::cmd_set_rgb_enable(false))?;
        {
            let mut st = shared.lock();
            st.rgb_on = false;
            st.light = settings;
        }
        *last_sig = Some(sig);
        return Ok(());
    }
    let frames = rgb::upload_frames(&settings);
    let total = frames.len();
    for (index, frame) in frames.iter().enumerate() {
        t.write_frame(frame)?;
        // BLE 写无响应，连续 30 多帧太快容易丢块，隔几帧给固件喘口气。
        if index % 6 == 5 && index + 1 < total {
            thread::sleep(Duration::from_millis(6));
        }
    }
    t.write_frame(&protocol::cmd_set_rgb_enable(true))?;
    {
        let mut st = shared.lock();
        st.rgb_on = true;
        st.light = settings;
    }
    *last_sig = Some(sig);
    Ok(())
}

/// 命令下发前的统一钳制。
fn clamp_request(shared: &Arc<Shared>, req: Request) -> Request {
    match req {
        Request::SetRealtimeRpm(rpm) => {
            let power = shared.lock().power_mode;
            Request::SetRealtimeRpm(clamp_rpm(&power, rpm))
        }
        other => other,
    }
}

fn apply_last_mode_now(
    t: &mut Box<dyn Transport>,
    mode: LastMode,
    shared: &Arc<Shared>,
    last_status: &mut Option<protocol::Status>,
) -> Result<(), String> {
    let power = shared.lock().power_mode;
    let result = match mode {
        LastMode::Gear(g) => set_fixed_gear(t, g, power),
        LastMode::Realtime(rpm) => {
            let rpm = clamp_rpm(&shared.lock().power_mode, rpm);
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
                st.power_mode = status.power_mode();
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

/// 无界面智能调速验证：连接设备，按官方方式进入智能模式（含 0x44 智能灯效），
/// 运行 `seconds` 秒后退出并恢复静音挡。结果同时写入 `%TEMP%\bs1ctl-smart.log` 与控制台。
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

    put!("bs1ctl 智能转速验证开始（{seconds}s，官方算法 + 智能灯效）");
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
    let app_cfg = crate::config::AppConfig::load();
    let mut cfg = SmartConfig::default();
    cfg.enabled = true;
    if let Some(curve) = app_cfg.smart_curve.clone() {
        cfg.curve = curve;
    }
    let mut last_status: Option<protocol::Status> = None;
    let mut last_keepalive = Instant::now();
    let started = Instant::now();
    let mut frames = 0u32;
    let mut tick = 0u32;
    let mut light_mode: u8 = 0;
    let mut light_initialized = false;
    let mut last_light_sent = 0u8;

    // 进入智能：先按官方顺序开灯（0x46 01），实时模式/灯效档位在下个周期补发。
    let _ = transport.write_frame(&protocol::cmd_set_rgb_enable(true));

    while started.elapsed() < Duration::from_secs(seconds) {
        // 读设备推送（0xEF 状态帧决定是否已在实时模式）
        for _ in 0..8 {
            match transport.read_frame(Duration::from_millis(160)) {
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
                let _ = transport.write_frame(&protocol::keepalive_frame(
                    last_status.map(|s| s.realtime()).unwrap_or(false),
                    tick,
                ));
            }
        }
        tick += 1;

        let reading = sensors.poll();
        let Some(temp) = reading.effective() else {
            thread::sleep(TICK_INTERVAL);
            continue;
        };
        let do_log = tick % 5 == 1;

        // 实时模式（以 0xEF 为准）
        let realtime = last_status.map(|s| s.realtime()).unwrap_or(false);
        if !realtime {
            if transport.write_frame(&protocol::cmd_enter_realtime()).is_ok() {
                thread::sleep(MODE_SWITCH_DELAY);
                if let Some(s) = last_status.as_mut() {
                    s.mode |= 0x01;
                }
            }
        }

        // 智能灯效：首次强制开灯 + 选档，之后仅跨档时发 0x44
        let cpu = reading.cpu_c.unwrap_or(temp);
        let gpu = reading.gpu_c.unwrap_or(temp);
        let mode = smart::light_mode(cpu, gpu, light_mode);
        if !light_initialized || mode != light_mode {
            if transport.write_frame(&protocol::cmd_set_smart_light(mode)).is_ok() {
                light_mode = mode;
                light_initialized = true;
                if mode != last_light_sent {
                    last_light_sent = mode;
                    put!("灯效档位 → m={mode}（CPU {} / GPU {}）", crate::sensors::fmt_temp(reading.cpu_c), crate::sensors::fmt_temp(reading.gpu_c));
                }
            }
        }

        // 目标转速：官方 floor 查表 + 与设备目标去重
        let device_target = last_status.map(|s| s.target_rpm).unwrap_or(0);
        match smart.update(Some(temp), &cfg, device_target) {
            Some(target) => match transport.write_frame(&protocol::cmd_set_realtime_rpm(target)) {
                Ok(()) => {
                    if do_log {
                        put!(
                            "{} → 目标 {} RPM（灯效 m={mode}）",
                            crate::sensors::fmt_temp(Some(temp)),
                            target
                        );
                    }
                }
                Err(e) => put!("设置转速失败: {e}"),
            },
            None => {
                if do_log {
                    put!(
                        "{} → 设备目标 {} RPM（无需下发，灯效 m={mode}）",
                        crate::sensors::fmt_temp(Some(temp)),
                        device_target
                    );
                }
            }
        }
        thread::sleep(TICK_INTERVAL);
    }

    // 官方退出顺序：0x24 → 0x44 00 → 0x46 恢复开灯；最后回到静音挡。
    let _ = transport.write_frame(&protocol::cmd_exit_realtime());
    thread::sleep(MODE_SWITCH_DELAY);
    let _ = transport.write_frame(&protocol::cmd_set_smart_light(0));
    let _ = transport.write_frame(&protocol::cmd_set_rgb_enable(true));
    let _ = transport.write_frame(&protocol::cmd_set_fixed_gear(Gear::Quiet));
    transport.close();
    put!(
        "结束：收到 {} 帧，已退出智能并恢复静音挡。日志 {}",
        frames,
        path.display()
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct PowerOnStartTransport {
        sent: Vec<Vec<u8>>,
        disconnected: bool,
    }

    impl Transport for PowerOnStartTransport {
        fn kind(&self) -> ConnKind {
            ConnKind::Ble
        }

        fn device_label(&self) -> String {
            "BS1 test".into()
        }

        fn read_frame(&mut self, _timeout: Duration) -> ReadResult {
            ReadResult::Timeout
        }

        fn write_frame(&mut self, frame: &[u8]) -> Result<(), String> {
            if self.disconnected {
                return Err("disconnected".into());
            }
            self.sent.push(frame.to_vec());
            Ok(())
        }

        fn close(&mut self) {}
    }

    #[test]
    fn power_on_start_updates_after_enabling_and_disabling() {
        let shared = Shared::new();
        let mut transport = PowerOnStartTransport::default();

        set_power_on_start(&mut transport, &shared, true).unwrap();
        assert!(shared.lock().power_on_start);

        set_power_on_start(&mut transport, &shared, false).unwrap();
        assert!(!shared.lock().power_on_start);
        assert_eq!(
            transport.sent,
            [
                protocol::cmd_set_power_on_start(true),
                protocol::cmd_set_power_on_start(false),
            ]
        );
    }

    #[test]
    fn power_on_start_preserves_previous_state_on_write_error() {
        let shared = Shared::new();
        shared.lock().power_on_start = true;
        let mut transport = PowerOnStartTransport {
            disconnected: true,
            ..PowerOnStartTransport::default()
        };

        assert!(set_power_on_start(&mut transport, &shared, false).is_err());
        assert!(shared.lock().power_on_start);
        assert!(transport.sent.is_empty());
    }
}
