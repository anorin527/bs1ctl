# bs1ctl — Flydigi BS1 散热器的极简控制器

用 Rust 重写的 [Flydigi BS1](https://www.flydigi.com/) 笔记本压风式散热底座控制器：单文件 **596 KB**、单进程、无第三方运行库、无广告无遥测，只保留「让风扇和灯光正常工作」所需的功能。逐字节复刻官方的智能转速算法与智能灯效。

[![Rust](https://img.shields.io/badge/Rust-1.82%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011-0078D4?logo=windows)](https://www.microsoft.com/windows)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![Release](https://img.shields.io/github/v/release/anorin527/bs1ctl?color=4CC2FF)](https://github.com/anorin527/bs1ctl/releases/latest)

## 为什么

官方客户端 FlydigiSpaceStation 为了管理一整条外设产品线（手柄、屏幕、散热器、OTA），安装后是 **272.5 MB / 1051 个文件** 的 .NET 6 WPF 应用，附带多个辅助进程、内核驱动、游戏手柄映射服务和广告模块。

而散热器本身只说一种 7 字节帧格式的串口协议。本项目用 Rust 重写了其中最小可用子集：

- **单文件 596 KB**，静态链接 CRT，无需安装 .NET / VC++ 运行库；
- **单进程**，启动即用，空闲时约 3 秒一次保活；
- 冷调深色自绘界面：渐变信息卡、分段挡位、胶囊开关、速度表与常驻提示条，不引入任何 UI 框架；
- 自绘矢量图标（风扇几何图形），窗口 / 任务栏 / 托盘都有，不依赖任何图片资源。

## 截图

| 主界面（信息区 + 控制区 + 曲线） | 智能转速（固件灯效） | 曲线编辑窗口 |
| --- | --- | --- |
| ![主界面](assets/gui-main.png) | ![智能转速](assets/gui-smart.png) | ![曲线编辑](assets/gui-curve.png) |

## 功能

**风扇**

- 固定挡位：静音 / 标准 / 强劲 / 超频（对应固件 1–4 挡，`0x08`）；
- 智能转速（与官方同算法）：读取 CPU（ACPI 热区）/ GPU（NVML）温度，取更热者查曲线线性插值得到目标转速，0.5 秒周期校准；目标每 100 ms 最多变化 20 RPM（≈200 RPM/s）微步进，从设备当前目标起步，不突跳；
- **实时转速显示与官方一致**：官方后台是 `while (!Close) { LoopTask(); Thread.Sleep(500); }`，每 500ms 读一次实测值 push 进 10 槽平均（≈5 秒窗口）；本程序同样按 500ms 采样、10 样本滑动平均（`AvgStack`，忽略 0 值），刷新节奏与官方一致；
  - 默认曲线随供电自动切换：5V 为官方配置曲线（30→1300 … 80~100→2700 RPM）；9V/20V 快充时 80°C 及以上节点抬到 3000（上限 3000）。曲线编辑器纵轴同步为 1000–3000，可拖动圆点、双击加点、右键删点、一键重置；
  - 目标转速会与设备 `0xEF` 上报的目标去重；进入实时模式、退出时恢复灯效与上次手动挡位。

**灯光与开关**

- 灯光开 / 关（`0x46`）；
- 灯光设置窗口：恒亮 / 呼吸 / 闪烁 / 渐变 / 关闭 5 种模式、18 色调色板、亮度 1–100%；**默认颜色与官方一致为纯蓝 (0,0,255)**（官方未动颜色滑条时的默认色），并支持「恢复默认颜色」；
- **智能灯效**：智能转速开启时自动切换到固件内置灯效（`0x44` 按温度档位 1–4 切换，颜色/动画/速率由固件决定），并与官方一致在智能模式下禁用灯光开关；
- 通电自启（`0x0C`，设备侧设置为一次性写入，固件不提供回读）；
- 开机自启（写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，并感知任务管理器「启动应用」里的禁用标记，禁用后开关显示为关）。

**连接与界面**

- 双通道自动连接：USB HID（`04A0:2501`，SetupAPI + 重叠 IO）优先，蓝牙 BLE（WinRT GATT，`0xFFF0/FFF1/FFF2`）兜底；
- 断线自动重连、3 秒保活、`0xEF` 状态推送解析；
- 单实例：重复启动只会把已有窗口提到前台，不会开第二个进程；
- 托盘常驻：左键显示/隐藏，右键菜单「打开界面 / 退出」；关闭按钮收进托盘（首次关闭弹气泡提示），`--tray` 启动后直接驻留托盘；托盘注册失败时自动重试 40 次，仍失败会退化为最小化到任务栏（日志见 exe 同目录 `bs1ctl-tray.log`），再次运行程序会唤起已有实例；
- 启动/重连后**以设备当前状态为准**（读取 `0x25`/`0xEF`）：设备在固定挡位就显示该挡位，不再用本机缓存覆盖；
- 退出程序时对齐官方：智能模式先 `0x24` 退出实时并恢复灯光，固定挡位则不发任何命令、设备保持现状；
- 配置持久化到 `%APPDATA%\BS1Ctl\config.ini`（上次挡位、曲线、灯光、窗口位置）；窗口位置在启动时会夹回可见桌面，避免换显示器后窗口跑到屏幕外；
- Per-Monitor V2 DPI 自适应（清单随 exe 内嵌）、Win11 深色标题栏、悬停/按下/选中三态反馈；主窗口客户区 440×446（窗口约 442×473），状态胶囊、大号转速、温度芯片、速度表、分段挡位与提示条层次清晰；「编辑曲线」放在智能转速同一行右侧；
- 提示条常驻显示：错误不再只在未连接时可见；也会解释智能模式接管灯光、超频挡需要快充供电、关闭窗口后仍在后台运行等状态；

## 与官方客户端对比

| | 官方 FlydigiSpaceStation | bs1ctl |
| --- | --- | --- |
| 安装体积 | 272.5 MB / 1051 文件 | **1 个 exe，596 KB** |
| 运行依赖 | .NET 6 运行时、VC++、多个驱动/服务 | 无（静态 CRT） |
| 进程 | 主程序 + LibBLE/LibHID/LibTemperatureSensor + 服务 + 驱动 | **单进程** |
| 基础风扇/挡位控制 | 有 | 有 |
| 自定义温度曲线 | 有 | 有（图表编辑器） |
| RGB 灯效 | 有（多种模式/多灯区） | 智能灯效（固件内置）+ 灯光开关 |
| 手柄映射 / 屏幕 / OTA / 广告 | 有 | 无 |
| 离线可用 | 需要登录/联网更新 | **完全离线** |

## 快速开始

1. 从 [Releases](https://github.com/anorin527/bs1ctl/releases/latest) 下载 `bs1ctl-gui.exe`（图形界面；同页另附 `bs1ctl.exe` 命令行工具）；
2. **先退出官方客户端**（它会独占 BLE 连接，否则本程序无法扫描到散热器）；
3. 双击运行。散热器通过 USB 连接时走 HID，纯蓝牙时走 BLE 自动连接；
4. 关闭窗口会收进托盘，不需要时右键托盘图标 → 退出。

> 系统要求：Windows 10 1809+ / Windows 11（x64）。程序为单文件 GUI，不需要安装。

## 使用说明

界面自上而下分为信息卡、控制卡、提示条与底部按钮：

| 区域 | 内容 |
| --- | --- |
| 信息区 | 状态胶囊（USB/蓝牙）、固件版本、设备名、当前转速、目标转速与速度表、CPU / GPU 温度芯片、当前模式 |
| 控制区 | 分段式固定挡位四按钮（附带供电与最高转速）；智能转速与「编辑曲线」；灯光 / 通电自启 / 开机自启三个开关（标签和开关整体都可点） |
| 提示条 | 错误优先展示；无错误时显示模式说明、快充要求或「关闭窗口后仍在后台运行」等提示 |
| 曲线编辑 | 点「编辑转速曲线」打开图表编辑窗口（横轴 20–100 °C、纵轴 1000–3000 RPM，上限随供电 5V=2700 / 快充=3000；快充时默认曲线 80°C 以上为 3000；拖动圆点调整，双击空白处添加，右键删除，可重置为官方默认曲线） |
| 底部 | 重新连接 / 灯光设置 / 退出（关闭按钮收进托盘，托盘不可用时最小化） |

托盘：左键切换显示/隐藏，右键菜单显示/退出。配置文件 `%APPDATA%\BS1Ctl\config.ini`。

### 命令行诊断

同一个 `bs1ctl.exe` 也包含命令行模式（与 GUI 共用核心库），用于无界面排查：

```
bs1ctl.exe --samples           # 采样 CPU/GPU 温度（验证温度源是否可用）
bs1ctl.exe --probe             # 只读探测：连接设备并打印状态帧（不改设置）
bs1ctl.exe --selftest          # 写入自检：逐条验证挡位/实时转速/灯光/自启
bs1ctl.exe --smart 30          # 无界面跑 30 秒智能调速
bs1ctl.exe --help
```

## 从源码构建

需要 Rust stable（已用 1.100.1 验证；`windows` crate 本身要求 1.78+）：

```powershell
# 安装 Rust：https://rustup.rs/
powershell -ExecutionPolicy Bypass -File build.ps1
```

产物：

| 文件 | 大小 | 说明 |
| --- | --- | --- |
| `target\release\bs1ctl-gui.exe` | 609,792 B | 图形界面 + 托盘 + 图标 + DPI 清单 |
| `target\release\bs1ctl.exe` | 521,216 B | 命令行诊断工具 |

构建脚本启用静态 CRT（`-C target-feature=+crt-static`），产物不依赖 VC++ 运行库。**不需要** Windows App SDK、.NET 或任何系统级安装。`build.rs` 会在有 MinGW `windres` 时把 `assets/app.ico` 与 `assets/app.manifest`（Per-Monitor V2 DPI 感知、asInvoker）编进 exe（找不到 windres 时跳过资源并给出 warning，可用 `BS1CTL_NO_ICON=1` 显式关闭）。

> 本项目开发环境没有可用的 crates.io TLS（schannel），依赖通过离线 vendor 目录提供；在正常网络环境下直接 `cargo build --release` 即可。离线搭建细节见 [docs/research/build-environment.md](docs/research/build-environment.md)。

## 实现要点

**轻量又好看的自绘 UI**

- 只用 `windows` crate 的 Win32 绑定（`Win32_Graphics_Gdi` + `GdiPlus` + `Dwm` + `WindowsAndMessaging`），没有 egui/iced/Slint 之类的 UI 框架；
- 卡片、圆角按钮、胶囊开关用 GDI+ 路径绘制（抗锯齿），文字用 GDI `DrawTextW`（ClearType 中文）；
- 所有控件都是命中测试出来的虚拟控件（无子窗口、无 `EDIT`），双缓冲绘制，窗口只有一个 HWND，无闪烁；
- 设计系统：`#0B1118` 背景、`#182837 → #121B25` 信息卡渐变、`#56C8FF` 强调色，14px 卡片 / 9px 控件圆角；字号与颜色分级，DPI 按 96 dpi 逻辑坐标缩放；
- 图标是 Pillow 脚本生成的超采样矢量几何图形（`assets/icons/` 里保留了 4 个候选），`windres` 编译进 exe 作为窗口/任务栏/托盘图标。

**传输层**（详见 [docs/PROTOCOL.md](docs/PROTOCOL.md)）

- 帧格式：`5A A5 | cmd | len | payload… | checksum`，`checksum = (cmd + len + Σpayload) & 0xFF`；
- HID 输出报文 32 字节：`[0]=0x01`，`[1..n-1]` 为帧去掉校验，`[n]=0x00`，`[31]=校验和`；
- BLE 用 GATT 写特征 `0xFFF2`（WriteWithoutResponse，失败回退带响应写）与通知特征 `0xFFF1`；
- 状态推送 `0xEF` 解析出挡位、模式、当前/目标转速；实时模式保活交替发送 `0x23`/`0x45`。

**智能转速**

- 温度源：ACPI 热区（性能计数器 `\Thermal Zone Information(*)\High Precision Temperature`，0.1 K）+ NVIDIA NVML（运行时 `LoadLibrary("nvml.dll")`，无编译期依赖）；
- 官方算法：取 CPU/GPU 更热者，查曲线（节点间线性插值）得到目标，500 ms 周期，目标与设备上报值相同则跳过；我方额外做了 20 RPM/100 ms 的微步进限速，从设备当前目标起步，避免突跳；此外实时转速按官方滑动平均显示；灯效档位按温度阈值分 4 档（CPU 60/85/90 °C，GPU 60/76/80 °C）；
- 温度源不可用时开关会提示「温度传感器不可用」，不影响手动控制。

## 目录结构

```
bs1ctl/
├─ Cargo.toml             # 双 bin：bs1ctl-gui（GUI）、bs1ctl（CLI）
├─ build.rs               # windres 编译 assets/app.rc → 图标 + DPI 清单
├─ build.ps1              # 一键构建 + 测试
├─ assets/
│  ├─ app.rc / app.ico    # 当前使用的图标
│  ├─ app.manifest        # Per-Monitor V2 DPI 感知 / asInvoker
│  └─ icons/              # 候选图标（png + 多尺寸 ico）
├─ src/
│  ├─ lib.rs              # 核心库入口
│  ├─ protocol.rs         # 协议帧/命令/状态解析（含单元测试）
│  ├─ transport.rs        # 传输抽象
│  ├─ hid.rs              # USB HID（SetupAPI + 重叠 IO）
│  ├─ ble.rs              # BLE（WinRT GATT）
│  ├─ device.rs           # 设备工作线程：连接/保活/状态/智能调速
│  ├─ sensors.rs          # CPU/GPU 温度（PDH + NVML）
│  ├─ smart.rs            # 官方曲线查表/灯效档位算法
│  ├─ config.rs           # 配置持久化
│  ├─ state.rs            # 共享状态与命令通道
│  ├─ autostart.rs        # 开机自启（HKCU Run + StartupApproved）
│  ├─ ui/                 # 自绘深色界面：mod（窗口/托盘/交互）、painter（GDI+ 绘制）、curve（曲线编辑窗口）
│  └─ bin/{gui.rs,cli.rs}
├─ docs/
│  ├─ PROTOCOL.md         # 协议逆向结果（帧格式、命令表、0xEF 字节表）
│  └─ research/           # 逆向过程、构建环境等研究资料
└─ assets/                # 截图
```

## 已知限制

- 仅支持 **Flydigi BS1**（USB HID / BLE）；BS2/BS2 Pro/BS3 使用不同传输与命令，未实现；
- 官方客户端正在运行时会独占 BLE 连接，本程序会显示「未发现设备」，请先退出官方客户端；
- USB HID 通道按设备固件行为实现，本仓库验证以 BLE 通道为主；
- 通电自启无法回读，界面显示的是最后一次写入值；
- 智能转速依赖 ACPI 热区/NVML，个别机器上可能拿不到温度（此时只能用固定挡位）；
- 智能灯效的颜色/动画/速率由设备固件决定，程序只能选择温度档位（与官方一致）；
- 托盘图标依赖资源管理器；若托盘不可用（例如未登录桌面），程序会改为显示/最小化主窗口并在提示条报错，不会静默消失。

## 研究资料

本项目附带完整的逆向与构建记录，供学习参考：

- [docs/research/official-app-analysis.md](docs/research/official-app-analysis.md) — 官方客户端散热器子系统的逆向分析（架构/BLE 协议/温控算法）；
- [docs/research/reverse-engineering.md](docs/research/reverse-engineering.md) — 逆向方法（ILSpy 反编译、字符串提取、THRM 交叉验证、HCI 抓包）；
- [docs/research/build-environment.md](docs/research/build-environment.md) — 无管理员/离线环境搭建便携 Rust 工具链与离线依赖；
- [docs/research/smart-mode-research.md](docs/research/smart-mode-research.md) — 官方「智能转速 + 智能灯效」的完整逆向：命令时序、0x44 字节、温度阈值与曲线数据；
- [docs/PROTOCOL.md](docs/PROTOCOL.md) — 可直接用于互操作的协议说明。

> 互操作性声明：本项目仅出于兼容目的对设备通信协议进行逆向与重实现，未复制官方源码或二进制；与飞智（Flydigi）官方无关联。

## 致谢与许可

- 协议交叉验证参考了 [TIANLI0/THRM](https://github.com/TIANLI0/THRM)（Go 实现的 BS 系列控制器）；
- 设备协议来自对官方客户端通信的观察，仅供互操作使用；
- 本项目使用 [MIT License](LICENSE) 发布，版权所有 (c) 2026 anorin527。
