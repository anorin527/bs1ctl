//! 开机自启（HKCU\Software\Microsoft\Windows\CurrentVersion\Run）。

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_SZ, REG_VALUE_TYPE,
};

const AUTOSTART_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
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

/// 自启项是否存在。
pub fn autostart_enabled() -> bool {
    // SAFETY: 只读 HKCU 下的 Run 项，句柄按需释放。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(AUTOSTART_KEY);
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

/// 设置/清除自启项。`cmd` 是完整命令行（如 `"C:\...\Bs1Ctl.App.exe" --tray`）。
pub fn set_autostart_cmd(cmd: &str, enabled: bool) -> Result<(), String> {
    // SAFETY: 写 HKCU 下的 Run 项。
    unsafe {
        let mut key = HKEY::default();
        let sub = wide(AUTOSTART_KEY);
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, pcw(&sub), None, KEY_ALL_ACCESS, &mut key);
        if rc.0 != ERROR_SUCCESS.0 {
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
                    Ok(())
                } else {
                    Err(format!("写入注册表失败（错误码 {}）", rc.0))
                }
            }
        } else {
            let val = wide(AUTOSTART_VALUE);
            let rc = RegDeleteValueW(key, pcw(&val));
            if rc.0 == ERROR_SUCCESS.0 || rc.0 == ERROR_FILE_NOT_FOUND.0 {
                Ok(())
            } else {
                Err(format!("删除注册表值失败（错误码 {}）", rc.0))
            }
        };
        let _ = RegCloseKey(key);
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
