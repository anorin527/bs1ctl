# 更新日志

本项目遵循 [语义化版本](https://semver.org/lang/zh-CN/)：版本号形如 `vMAJOR.MINOR.PATCH`。

## v0.1.0 — 2026-12-05

首个公开版本。

### 新增

- 托盘小窗 GUI：连接状态、当前/目标转速、模式与固件版本展示。
- 固定挡位控制：静音 / 标准 / 强劲 / 超频（`0x08`）。
- 实时转速滑杆（`0x23` + 50 ms + `0x21`，拖动节流 150 ms）。
- 灯光开关（`0x46`）、通电自启（`0x0C`）、开机自启（HKCU Run）。
- 双传输：USB HID（`04A0:2501`，SetupAPI + 重叠 IO）优先，蓝牙 BLE（WinRT GATT，`0xFFF0/FFF1/FFF2`）兜底。
- 断线自动重连、3 秒保活、`0xEF` 状态推送解析、配置持久化（`%APPDATA%\BS1Ctl\config.ini`）。
- 命令行诊断：`--probe`（只读探测）、`--selftest`（写入自检），日志实时写入 `%TEMP%\bs1ctl-probe.log`。
- 版本管理：首个提交、`v0.1.0` tag、GitHub Release（附本地构建的单文件 exe）。

### 验证

- 在真实 Flydigi BS1（BLE）上通过全流程验证：连接、状态解析、四挡切换、实时转速、灯光、通电自启。
- 13 个单元测试全部通过（帧编解码 / 校验和 / HID 报文布局 / BLE 粘包重同步）。
- 发布 exe 为单文件、静态 CRT、无第三方 DLL，约 427 KB；同机官方客户端安装目录 272.5 MB。
