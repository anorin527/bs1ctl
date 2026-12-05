//! 开机自启（HKCU\Software\Microsoft\Windows\CurrentVersion\Run）。
//!
//! 自启项会被任务管理器 / Windows 设置的「启动」页面列出。用户如果在任务管理器里
//! 把本程序「禁用」，Windows 不会删除 Run 值，而是在
//! `Explorer\StartupApproved\Run` 下写一条二进制标记。因此判断「是否真的会自启」
//! 必须同时检查 Run 值存在 + StartupApproved 未被禁用。

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_SZ, REG_VALUE_TYPE,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APPROVED_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
const AUTOSTART_VALUE: &str = "Bs1Ctl";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pcw(v: &[u16]) -> PCWSTR {
    PCWSTR(v.as_ptr())
}

/// 当前进程 exe 的完整路径。
pub fn exe_path() -> String {
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    let mut buf = vec![0u16; 2048];
    // SAFETY: 传入有效可写缓冲，API 只写该缓冲。
    let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if n == 0 || n >= buf.len() {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n])
}

/// 读取 StartupApproved 标记的原始字节；不存在时返回 None。
fn approved_flag() -> Option<Vec<u8>> {
    // SAFETY: 只读 HKCU 下的 StartupApproved\Run，句柄按需释放。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(APPROVED_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key).0
            != ERROR_SUCCESS.0
        {
            return None;
        }
        let val = wide(AUTOSTART_VALUE);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len: u32 = 0;
        let rc = RegQueryValueExW(key, pcw(&val), None, Some(&mut ty), None, Some(&mut len));
        if rc.0 != ERROR_SUCCESS.0 || len == 0 || len > 64 {
            let _ = RegCloseKey(key);
            return None;
        }
        let mut data = vec![0u8; len as usize];
        let mut got = len;
        let rc = RegQueryValueExW(
            key,
            pcw(&val),
            None,
            Some(&mut ty),
            Some(data.as_mut_ptr()),
            Some(&mut got),
        );
        let _ = RegCloseKey(key);
        if rc.0 != ERROR_SUCCESS.0 {
            return None;
        }
        data.truncate(got as usize);
        Some(data)
    }
}

/// Run 值是否存在。
fn run_value_exists() -> bool {
    // SAFETY: 只读 HKCU 下的 Run 项，句柄按需释放。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(RUN_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key).0
            != ERROR_SUCCESS.0
        {
            return false;
        }
        let val = wide(AUTOSTART_VALUE);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len: u32 = 0;
        let rc = RegQueryValueExW(key, pcw(&val), None, Some(&mut ty), None, Some(&mut len));
        let _ = RegCloseKey(key);
        rc.0 == ERROR_SUCCESS.0 && len > 0
    }
}

/// StartupApproved 标记是否表示「已禁用」。
///
/// 标记是 12 字节二进制：首字节最低位为 0 表示启用（0x02/0x06），为 1 表示禁用
/// （0x03/0x07）。没有标记时视为启用。
fn approved_disabled() -> bool {
    match approved_flag() {
        Some(bytes) => bytes.first().map(|b| b & 0x01 == 1).unwrap_or(false),
        None => false,
    }
}

/// 删除 StartupApproved 里的残留标记（启用/关闭时都清掉，避免状态不一致）。
unsafe fn clear_approved(key: HKEY) {
    let val = wide(AUTOSTART_VALUE);
    let _ = RegDeleteValueW(key, pcw(&val));
}

/// 自启项是否**真正生效**（Run 值存在且没有被任务管理器禁用）。
pub fn autostart_enabled() -> bool {
    run_value_exists() && !approved_disabled()
}

/// 设置/清除自启项。`cmd` 是完整命令行（如 `"C:\...\bs1ctl-gui.exe" --tray`）。
pub fn set_autostart_cmd(cmd: &str, enabled: bool) -> Result<(), String> {
    // SAFETY: 写 HKCU 下的 Run 项与 StartupApproved 标记。
    unsafe {
        let mut approved = HKEY::default();
        let approved_sub = wide(APPROVED_KEY);
        let approved_ok =
            RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&approved_sub), None, KEY_ALL_ACCESS, &mut approved)
                .0
                == ERROR_SUCCESS.0;

        let mut key = HKEY::default();
        let sub = wide(RUN_KEY);
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key);
        if rc.0 != ERROR_SUCCESS.0 {
            if approved_ok {
                let _ = RegCloseKey(approved);
            }
            return Err(format!("打开注册表失败（错误码 {}）", rc.0));
        }
        let result = if enabled {
            if cmd.is_empty() {
                Err("自启命令行不能为空".to_string())
            } else {
                let mut data = wide(cmd);
                data.pop(); // REG_SZ 写入不含结尾 NUL
                let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
                let val = wide(AUTOSTART_VALUE);
                let rc = RegSetValueExW(key, pcw(&val), None, REG_SZ, Some(bytes));
                if rc.0 == ERROR_SUCCESS.0 {
                    // 清掉任务管理器遗留的「已禁用」标记，让系统真正启动。
                    if approved_ok {
                        clear_approved(approved);
                    }
                    Ok(())
                } else {
                    Err(format!("写入注册表失败（错误码 {}）", rc.0))
                }
            }
        } else {
            let val = wide(AUTOSTART_VALUE);
            let rc = RegDeleteValueW(key, pcw(&val));
            if approved_ok {
                clear_approved(approved);
            }
            if rc.0 == ERROR_SUCCESS.0 || rc.0 == ERROR_FILE_NOT_FOUND.0 {
                Ok(())
            } else {
                Err(format!("删除注册表值失败（错误码 {}）", rc.0))
            }
        };
        let _ = RegCloseKey(key);
        if approved_ok {
            let _ = RegCloseKey(approved);
        }
        result
    }
}

/// 用当前进程 exe + `--tray` 设置自启。
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let exe = exe_path();
    if enabled && exe.is_empty() {
        return Err("获取程序路径失败".to_string());
    }
    let cmd = format!("\"{exe}\" --tray");
    set_autostart_cmd(&cmd, enabled)
}
