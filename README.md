# bs1ctl

**Flydigi BS1 散热器的极简 Windows 控制程序** —— 用一个约 427 KB 的单文件程序，替代官方
FlydigiSpaceStation（272.5 MB / 1051 个文件）里与散热器有关的那一小块功能。

*Minimal Rust tray controller for the Flydigi BS1 laptop cooler. Single-file Windows binary,
BLE + USB HID, reverse-engineered protocol, no .NET/WPF, no background service, no network.*

[![Release](https://img.shields.io/github/v/release/anorin527/bs1ctl?label=release)](https://github.com/anorin527/bs1ctl/releases)
[![License](https://img.shields.io/github/license/anorin527/bs1ctl)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-blue)

![界面截图](assets/bs1ctl-main.png)

## 目录

- [背景](#背景)
- [功能](#功能)
- [与官方客户端对比](#与官方客户端对比)
- [快速开始](#快速开始)
- [使用](#使用)
- [技术实现](#技术实现)
- [开发](#开发)
- [已知限制](#已知限制)
- [版本发布](#版本发布)
- [参考与致谢](#参考与致谢)
- [许可证](#许可证)

## 背景

官方 `FlydigiSpaceStation` 是面向飞智全家桶（手柄、屏幕、散热器）的 WPF 客户端：主程序 DLL 就有
58.5 MB，安装目录里还有手柄驱动、虚拟 HID、固件烧录器、温度传感器桥、广告与更新器等。它对本机
BS1 散热器真正做的事只有一件：**收发几帧 6～16 字节的串口式协议**。

`bs1ctl` 把这部分单独用 Rust 重写：不安装驱动、不常驻服务、不联网，开机自启时只是一个托盘图标。

## 功能

- **托盘小窗**：连接状态、当前/目标转速、工作模式与固件版本；关窗口收进托盘，左键显示/隐藏，右键退出。
- **固定挡位**：静音 / 标准 / 强劲 / 超频（协议 `0x08`）。
- **实时转速**：滑杆 500～4000 RPM，拖动节流发送（`0x23` + 50 ms + `0x21`）。
- **灯光开关**（`0x46`）、**通电自启**（`0x0C`）、**开机自启**（写 `HKCU\...\Run`，以 `--tray` 启动）。
- **双通道**：USB HID（`04A0:2501`，插线即用）优先，蓝牙 BLE（`0xFFF0/FFF1/FFF2`，未配对可用）兜底。
- **断线自动重连**、3 秒保活、`0xEF` 状态推送解析、配置持久化。
- **零依赖**：单 exe、静态 CRT，仅导入系统 DLL；无网络请求、无遥测、无广告。

| 连接后 | 点「标准」 | 点「静音」 |
|---|---|---|
| ![连接后](assets/bs1ctl-main.png) | ![标准挡](assets/bs1ctl-standard.png) | ![静音挡](assets/bs1ctl-quiet.png) |

## 与官方客户端对比

| 项目 | 官方 FlydigiSpaceStation | bs1ctl |
|---|---|---|
| 体积 | 272.5 MB / 1051 个文件（主 DLL 58.5 MB） | **约 427 KB 单个 exe** |
| 运行时 | .NET 6 WPF + 多个后台进程 / 服务 / 驱动 | 单进程（1 UI 线程 + 1 设备线程），无需驱动 |
| 支持设备 | 手柄、屏幕、散热器全系 | 仅 BS1 散热器 |
| 手柄映射 / 虚拟 HID / 固件烧录 | 有 | 无（与本项目无关） |
| 灯效编辑 / 屏幕 / 广告 / 更新器 / 遥测 | 有 | 无 |
| 温度自动曲线 | 有（LibreHardwareMonitor 读 CPU/GPU 温度） | 无（见[已知限制](#已知限制)） |
| 散热器基础控制 | 有 | ✅ 对等（挡位 / 实时转速 / 灯光 / 自启 / 状态） |
| 网络请求 | 有 | 零 |

## 快速开始

### 方式一：下载 Release

到 [Releases](https://github.com/anorin527/bs1ctl/releases) 下载 `bs1ctl.exe`（本地构建，静态 CRT），
双击即可运行；无需安装、无需运行库。

### 方式二：从源码构建

需要 [Rust](https://rustup.rs/) stable（`rustc ≥ 1.82`）：

```powershell
git clone https://github.com/anorin527/bs1ctl.git
cd bs1ctl
cargo build --release
# 产物：target\release\bs1ctl.exe
```

可选：静态链接 CRT（发布版 CI 使用，exe 不依赖 VC++ 运行库）：

```powershell
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release
```

## 使用

> **前置条件**：BS1 是 BLE 单中心设备。使用蓝牙时，请先**完全退出官方 FlydigiSpaceStation**
> （否则设备被官方占用，程序扫不到广播）；或者直接给 BS1 插 USB 数据线（走 HID，不占用蓝牙）。

运行 `bs1ctl.exe` 后：

```
状态：已连接（蓝牙）  Flydigi BS1
转速：1300 RPM    目标：1300 RPM
模式：固定挡位 · 静音
固定挡位   [静音] [标准] [强劲] [超频]
手动转速（实时模式）  ──────●────────  1300 RPM
[✓] 灯光   [ ] 通电自启   [ ] 开机自启
[重新连接]        [退出]
```

- **关闭窗口** = 收进托盘，程序继续运行并保持连接；托盘右键可退出。
- **开机自启** 写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Bs1Ctl`，命令行为
  `"...\bs1ctl.exe" --tray`。
- 配置文件：`%APPDATA%\BS1Ctl\config.ini`（上次挡位/转速、窗口位置、自启状态）。

### 命令行参数

| 参数 | 说明 |
|---|---|
| `--tray` | 启动后只驻留托盘，不显示窗口（开机自启使用） |
| `--probe` | 不开界面，连接设备做只读查询，结果实时写入 `%TEMP%\bs1ctl-probe.log`（约 10 秒） |
| `--selftest` | 在 `--probe` 基础上做写入自检（挡位→实时转速→灯光→自启→复原），会真实转动风扇 |

GUI 子系统没有控制台，程序把 panic 信息写到 `%TEMP%\bs1ctl-panic.log`。

## 技术实现

官方客户端用内嵌 WCH 原生 DLL 走 BLE、用 HidSharp 走 USB HID；本程序分别用 WinRT GATT 与
Win32 SetupAPI/HID 重新实现。协议细节（帧格式、命令表、状态推送、时序、真机抓包）见
**[docs/PROTOCOL.md](docs/PROTOCOL.md)**。

```
5A A5 | CMD | LEN | PAYLOAD ... | CHECKSUM     // CHECKSUM = (CMD + LEN + Σpayload) & 0xFF
```

| 模块 | 职责 |
|---|---|
| `src/protocol.rs` | 帧编解码、校验和、命令构造、`0xEF` 状态解析、HID 报文封装（含单元测试） |
| `src/transport.rs` | `Transport` trait：HID / BLE 共用接口，自动选择传输 |
| `src/hid.rs` | USB HID：SetupAPI 枚举 + `HidP_*` + 重叠 IO 读写线程 |
| `src/ble.rs` | BLE：WinRT 广播扫描 + `BluetoothLEDevice` + GATT 通知/写入，含帧重同步 |
| `src/device.rs` | 设备线程：连接/重连、保活、命令队列、状态回填；`--probe/--selftest` 诊断 |
| `src/gui.rs` | 纯 Win32 托盘小窗（`CreateWindowExW` + `msctls_trackbar32` + `Shell_NotifyIconW`），无第三方 UI 依赖 |
| `src/config.rs` | `%APPDATA%\BS1Ctl\config.ini` 读写 |
| `src/state.rs` | UI 线程与设备线程之间的共享状态 / 命令定义 |

依赖只有微软官方的 [`windows`](https://crates.io/crates/windows) 0.62 crate。

## 开发

```powershell
cargo test                 # 13 个单元测试：帧编解码 / 校验和 / HID 报文布局 / BLE 粘包重同步
cargo build --release
```

发布流程：改 `Cargo.toml` 版本号 → 更新 `CHANGELOG.md` → `cargo build --release`（可选静态 CRT）
→ 提交并打 tag（`vX.Y.Z`）→ 推送 `main` 与 tag → 把构建出的 `bs1ctl.exe` 附到对应 GitHub Release。

## 已知限制

1. **仅适配 BS1**。同系列 BS2 / BS2 Pro / BS3 使用 HID 协议（VID `0x37D7`，25 字节报文），本程序未适配。
2. **没有温度自动曲线**。官方用 LibreHardwareMonitor 驱动读 CPU/GPU 温度；本程序只提供固定挡位与手动转速。
3. **灯效只有开/关**，没有官方 RGB 灯效编排与帧上传（`0x41/0x42/0x43/0x47`）。
4. **通电自启** 设备端无回读，界面勾选状态只代表本程序最后写入的值。
5. **USB HID 路径**已编译并通过代码审查，但首发版本的真机验证是在 BLE 上完成的。
6. 不实现固件烧录；`0x47` 帧越界有写坏固件的风险，本项目完全不发送该命令。

## 版本发布

- 版本号遵循语义化版本，变更记录见 [CHANGELOG.md](CHANGELOG.md)。
- 每个 `v*` tag 对应一个 [Release](https://github.com/anorin527/bs1ctl/releases)，附该版本编译好的 `bs1ctl.exe`。

## 参考与致谢

- [TIANLI0/THRM](https://github.com/TIANLI0/THRM)（MIT）：飞智 BS 系列的 Go 实现，用于协议交叉验证。
- [`windows`](https://crates.io/crates/windows) crate：Win32 / WinRT 绑定。
- 官方客户端：仅用于逆向分析与互操作性验证，本仓库不包含其任何代码或二进制。

## 许可证

[MIT](LICENSE) © 2026 anorin527
