//! 把应用图标（assets/app.ico）和 DPI 清单（assets/app.manifest）编译进 exe 资源。
//!
//! 优先用 MinGW 的 `windres`；没有 windres（例如只装了 MSVC 工具链）时自动跳过，
//! 程序仍能正常编译运行，只是 exe 没有资源图标（窗口/托盘仍会加载默认图标）。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets = manifest.join("assets");
    let rc = assets.join("app.rc");
    println!("cargo:rerun-if-changed={}", rc.display());
    println!("cargo:rerun-if-changed={}", assets.join("app.ico").display());
    println!("cargo:rerun-if-changed={}", assets.join("app.manifest").display());

    if std::env::var_os("BS1CTL_NO_ICON").is_some() {
        return;
    }
    if !rc.exists() {
        println!("cargo:warning=缺少 assets/app.rc，跳过图标资源");
        return;
    }

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let obj = out.join("app_icon.o");
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        let result = Command::new(tool)
            .arg("--include-dir")
            .arg(&assets)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj)
            .arg(&rc)
            .status();
        match result {
            Ok(status) if status.success() => {
                println!("cargo:rustc-link-arg={}", obj.display());
                return;
            }
            _ => continue,
        }
    }
    println!(
        "cargo:warning=未找到 windres（MinGW binutils），本次构建不带 exe 图标；可设置 BS1CTL_NO_ICON=1 关闭该提示"
    );
}
