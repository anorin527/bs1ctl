# BS1「智能转速」与配套特殊光效 —— 官方客户端实现调研

> 调研对象：官方 FlydigiSpaceStation（WPF/.NET，反编译源码见 `官方反编译源码\**`）在 BS1 散热器上的「智能转速」模式及其强制光效。
> 证据分级：**【官方证据】** = 反编译官方 C# 源码/官方配置文件；**【THRM 推测】** = 第三方 Go 实现 THRM 的协议文档、固件逆向与抓包（主要针对 BS2Pro，BS1 部分需真机复核）。
> 结论一句话：**官方智能转速完全在 app 侧算 RPM（0x23 进实时 + 0x21 下发），同时把灯光强制切到固件内置的「智能灯效」（只用 0x44 一个字节选档，0x46 负责开灯）；0x44 只下发档位序号 1~4，颜色/动画/速率/亮度全部由固件决定，app 在智能模式下甚至禁用了颜色/亮度/速度控件并跳过整套 RGB 帧上传（0x41/0x42/0x43/0x47 完全不用）。**

---

## 0. TL;DR（可直接照抄的字节）

BS1 的 BLE 帧格式：`5A A5 | cmd(1) | len(1) | payload(len-2) | checksum = sum(cmd,len,payload) & 0xFF`。
BLE 直接写 FFF2（0xFFF2，notify 走 FFF1，service FFF0，见 `官方反编译源码\BLEServiceController\Options\BLEOptions.cs`）。
HID 输出报文（32 字节，官方 BS1 专用分支见 `官方反编译源码\LibHID\LibHID\HIDClient.cs:327-355`）：`[0]=报告ID(BS1=0x01)`、`[1..n-1]=整帧去掉校验`、`[n]=0x00`、`[31]=校验和`，其余补 0。
**注意**：官方 app 会隐藏 BS1 的有线模式，BS1 用户实际只走 BLE（`docs/research/official-app-analysis.md:75,136,519`；THRM 观察 BS1-over-HID 的 0xEF 首字节编码不同），HID 封装仅用于代码级对照/未来兼容。

### 0.1 智能转速进入（官方 BS1 实际顺序）

| 步 | 用途 | BLE 裸帧（hex） | HID 32B（BS1，示例） | 触发条件 |
|---|---|---|---|---|
| 1 | 0x46 开灯 | `5A A5 46 03 01 4A` | `01 5A A5 46 03 01 00 …00 4A` | 进入智能时**必发**（等价于把 RGB 模式置 INTELLIGENT 后的开灯动作） |
| 2 | 0x23 进入实时模式 | `5A A5 23 02 25` | `01 5A A5 23 02 00 …00 25` | 仅当 0xEF 状态帧报告的 `DeviceMode != SMART` 时发；已 SMART 则跳过 |
| 3 | 0x44 智能灯效档位 | `5A A5 44 03 0m <crc>`，m=1..4 | `01 5A A5 44 03 01 00 …00 48`（m=1 例） | 仅当「温度映射档位」与上次不同才发（`ModeChanged()`） |
| 4 | 0x21 目标转速 | `5A A5 21 04 <lo> <hi> <crc>`（u16 LE） | `01 5A A5 21 04 lo hi 00 …00 crc` | 仅当目标 RPM ≠ 0xEF 报告的当前目标 RPM 时发 |

> 官方 0x46 与 0x23/0x21/0x44 是**两个线程**发出的（`SetRGBModeVisibility` 起线程发 0x46，`SmartModeChecked` 起线程跑调速），顺序不保证严格串行；我方实现建议固定为 0x46 → 0x23 → 0x44 → 0x21。

### 0.2 每 500ms 循环（页面打开时）

| 用途 | BLE 帧 | 说明 |
|---|---|---|
| 0x21 更新转速 | `5A A5 21 04 lo hi crc` | 目标 ≠ 0xEF 目标才发 |
| 0x44 切灯效档 | `5A A5 44 03 0m crc` | 跨温度阈值才发 |
| 0x46 开灯 | 不重复发 | 只在进入智能时发一次 |

### 0.3 退出智能

| 步 | 用途 | BLE 裸帧 | 说明 |
|---|---|---|---|
| 1 | 0x24 退出实时模式 | `5A A5 24 02 26` | 官方通过把 `FanSpeedMode` 置 STOP 后跑一次调速服务触发 |
| 2 | 0x44 00 复位动态灯效 | `5A A5 44 03 00 47` | 下一 500ms 循环由智能灯光服务发出（见 §3.4） |
| 3 | 0x46 恢复原灯状态 | 开：`5A A5 46 03 01 4A` / 关：`5A A5 46 03 00 49` | 恢复 `LastNotSmartRGBMode` 对应的开关状态；我方只有开/关，可直接按上次 RGB 开关恢复 |

---

## 1. 官方智能转速完整时序（BS1）

### 1.1 UI 触发：`SmartModeChecked = true`（`官方反编译源码\mainapp\BS1ConfigViewModel.cs:1340-1409`）

setter 内部（官方证据，逐行）：

1. `:1348` 守卫：值未变或 `!_isInited` 直接 return。
2. `:1354-1357` 写配置：`Input.FanSpeedType = SmartType`、`Input.FanSpeedConfig.FanSpeedMode = INTELLIGENT`、`Input.SettingMode = SettingMode.SMART`、`Output.DeviceMode = FanSpeedDeviceMode.SMART`。
3. `:1358` `WriteableCache.WriteConfig()`（写 `BS1InputConfigCache.fdg`）。
4. `:1359` `SetConfig()`（把 Input 灌进服务）。
5. `:1362` **`RGBModeSelectedIndex = 4`** → 灯光模式被强制设为 `RGBMode.INTELLIGENT`。
6. `:1365-1368` 起线程立即跑一次 `UpdateFanSpeedService`（→ 0x23 + 0x21）。
7. `:1373-1377` 清空手动挡位勾选（`FixFreqChecked/Mode1..4`）。
8. `:1379` `TriggerConfig()`：让下一个 500ms 循环执行 `SetRGBConfig()/SetConfig()`。
9. `:1380` `SetRGBModeVisibilityBS2(true)`（BS1 分支内部直接 return）。

`RGBModeSelectedIndex = 4` 的 setter（`:764-783`）：`Input.RGBMode = (RGBMode)value;`（非 INTELLIGENT 时更新 `Input.LastNotSmartRGBMode`）→ `SetRGBModeVisibility()`。
`SetRGBModeVisibility()`（`:3313-3332`，仅 `IsBS1Serial`）：`SetRGBModeVisibilityOnly()`（隐藏颜色/亮度/速度控件，`:3235-3263`），再起线程按 `Input.RGBMode == STOP ? RGBSetOff : RGBSetOn` 发 **0x46 00 / 0x46 01**（`RGBSetOffService.cs:17-21`、`RGBSetOnService.cs:17-21`，成功判据 ack[0]==1），最后 `TriggerConfig()`。

### 1.2 每周期：`UpdateFanSpeedService.Run`（`官方反编译源码\BLEServiceController\BLEServiceController.Service\UpdateFanSpeedService.cs:86-119`）

按代码顺序：

1. `:69-78` `FromSmartForced2Top()`：若上一次观察到设备是 SMART、而本次 0xEF 报告设备已不是 SMART（例如用户按了机身按钮退出），则 `SwitchTo(STOP)` + `StopSmartMode()`（0x24）并 return。`:93` 记录 `lastConsultSpeed = output.FanSpeedConsultResult.TargetSpeed`（来自 0xEF）。
2. `:94-98` `FanSpeedMode == STOP` → 0x24，return。
3. `:99-102` `FanSpeedMode == TEMP_CLOSE_INTELLIGENT`（关应用时用）→ 0x24，return。
4. `:103-106` `FanSpeedPrepareService.CheckAndStart()`（`:34-42`）：若 0xEF `DeviceMode != SMART` → `FanSpeedStartSmartService.Run()` = **0x23**（重试 10 次，ack 为 1 或 3 算成功，`:14-25`）。失败则 return。
5. `:107` `Output.DeviceMode = SMART`。
6. `:108` `fanSpeedModeService.UpdateCurve(deviceType)`：**每次循环都重读 JSON 曲线**。
7. `:109-111` 取 `TemperatureService.LastRecordCPUTemperature / GPUTemperature`。
8. `:113-116` `num = Convert(cpu, gpu)`；**`if (num == lastConsultSpeed && num != 0) return true;`**（设备 0xEF 目标已等于本次目标 → 不发 0x21）。
9. `:118` `fanSettingService.UpdateFanSpeedData(num)` → **0x21**（u16 LE，成功判据 ack payload[0] 非 0）。

### 1.3 循环频率

| 场景 | 周期 | 做什么 | 证据 |
|---|---|---|---|
| BS1 配置页打开 | **500ms** | `LoopTask()`：`ConfigAndRun()` + `Run(always)`；always = `GetRssiService`、`TemperatureService`、`UpdateRGBIntelligentModeService`；若智能则再跑 `UpdateFanSpeedService` | `BS1ConfigViewModel.cs:2457`、`:2592-2697`、`:2653-2654`、`:2296-2301`、`:2672-2681` |
| 页面关闭（后台） | **1000ms** | `StartFanSpeedLoop()` 只跑 `TemperatureService` + `UpdateFanSpeedService`（**灯光不再更新**） | `官方反编译源码\mainapp\MainWindowViewModel.cs:3176-3221`（`:3198-3202`） |

### 1.4 关闭智能 / 关闭应用 / 断连 / 挂起恢复

- **关闭智能**（`SmartModeChecked = false`，`BS1ConfigViewModel.cs:1384-1403`）：`FanSpeedType=FixedType`、`FanSpeedConfig.FanSpeedMode=STOP`、`Output.DeviceMode=SHUTDOWN`、起线程跑一次 `UpdateFanSpeedService`（→ **0x24**）、`RestoreNotSmartRGBIndex()`（`:3230-3233` 恢复 `LastNotSmartRGBMode`）、`TriggerConfig()`（下一循环恢复普通灯效：先 0x46，再按模式上传 RGB 帧；`UpdateRGBIntelligentModeService` 会发 **0x44 00**）。
- **关闭应用**（`MainWindowViewModel.cs:2865-2914` `CloseBSServiceAsync`）：仅当 `Output.DeviceMode == SMART` 时执行：`FanSpeedMode = TempFanSpeedMode = TEMP_CLOSE_INTELLIGENT`、`DeviceMode = SHUTDOWN`，`UpdateFanSpeedService` ×2（→ 0x24）+ `UpdateRGBIntelligentModeService` ×2；随后 BS1 按 `Input.RGBMode == STOP ? 0x46 00 : 0x46 01` 恢复灯开关。**注意：BS1 分支的这一路径不会补发 0x44 00**（`TEMP_CLOSE_INTELLIGENT → 0x44 0` 只在 BS2 家族分支里，`UpdateRGBIntelligentModeService.cs:73-108`）。
- **断连重连**（`BS1ConfigViewModel.cs:2749-2802` `ReConnectDevice`）：`LoadCacheFanSpeedMode()`；BS1 再按 `Input.RGBMode` 发 0x46 开/关（`:2766-2776`）；`TriggerConfig()`。**官方 BS1 没有显式的 0x44 重放**（BS2 家族在 `MainWindowViewModel.cs:3150-3164` 有专门的 0x44 重放 hack）。
- **系统挂起/恢复**（`BS1ConfigViewModel.cs:2339-2383`）：Suspend 时 `_isInited=false`；Resume 后 `RepaireFanSpeedMode(12000)`（固定 12s，参数未使用）检查：若 `FanSpeedMode==INTELLIGENT && (!SmartModeChecked || oc.FanSpeedMode!=INTELLIGENT)` → `SettingMode=SMART`、`DeviceMode=SMART`、`SmartModeChecked=true`。
- **连接成功后 UI 反推**（`:3115-3145`）：`0xEF.DeviceMode == SMART → SmartModeChecked = true`；并同步 `FanSpeedConfig.FanSpeedMode = DeviceMode!=SMART ? STOP : INTELLIGENT`。
- **加载缓存**（`:2415-2455` `LoadCacheFanSpeedMode`）：缓存里 `FanSpeedMode==INTELLIGENT` → `SettingMode=SMART`、`SmartModeChecked=true`、起线程跑一次 `UpdateFanSpeedService`（恢复实时模式 + 转速）。

### 1.5 app 侧算 vs 设备侧算（型号差异）

**【官方证据】所有机型（BS1 / BS2 / BS2Pro / BS2ProIP / None）的风扇智能调速都由 app 计算**：app 读本机 LibreHardwareMonitor 温度 → 查 JSON 曲线 → 0x23 进实时 + 0x21 下发目标转速。**没有任何「把温度-转速曲线/阈值下发给设备、让设备自己闭环调速」的命令**：

- 0x26（`FanSpeedModeSettingProto`，`:38`）写的是「4 个固定挡位各自的 RPM」`[gearIdx 0..3, rpm_lo, rpm_hi]`，是手动挡位自定义，智能模式从不使用它。
- 0x0D（`SetSmartStartStopProto`）是「智能启停」开关（停/开风扇的独立功能），与温度-转速曲线无关；官方 BS1 设置页也有该选项（`BS1ConfigViewModel.cs:2011-2032` 的 `SelectedSmartStartStopModeIndex` setter 发 0x0D）。
- 设备侧唯一的「智能」痕迹是 0xEF 状态帧里的 SMART 位（`payload[1] bit0`），表示**当前处于实时模式**，不是设备内部算法。

型号差异仅在灯效分支：BS1 用 `RGBMode.INTELLIGENT` + 0x44 单字节；BS2 家族用 `BS2SmartRGBMode` + 0x44，并且带「0x44 重放」补丁（`UpdateRGBIntelligentModeService.cs:73-108`、`MainWindowViewModel.cs:3150-3164`）。

---

## 2. 特殊光效（重点）

### 2.1 用到的命令与参数字节

**【官方证据】BS1 智能光效只用两条命令：**

| 命令 | 方向/payload | 含义 | 证据 |
|---|---|---|---|
| **0x44** | 1 字节：0/1/2/3/4/5 | 「智能灯效档位/固件原生动态模式」`RGBSetIntelligentModeProto`；0=关闭，1~4=温度档位，5=超频专用 | `官方反编译源码\BLEServiceController\BLEServiceController.Protocol\BLE\RGBSetIntelligentModeProto.cs`（cmdId=68）；下发 `RGBSetIntelligentModeService.SetMode` → `TrySendMsg(10, {mode})` |
| **0x46** | 1 字节：1/0 | 灯光总开关 `RGBSetOnProto`（cmdId=70），进入智能时发 1 | `RGBSetOnService.cs:17-21` / `RGBSetOffService.cs:17-21` |

**BS1 智能光效不使用** 0x41/0x42/0x43（RGB 帧准备/传输/提交）与 0x47（帧写入）、0x48（挡位灯）：`官方反编译源码\BLEServiceController\BLEServiceController.Service\UpdateRGBConfigService.cs:103-116` 明确 `if (isBS1 && mode == RGBMode.INTELLIGENT) return true;`——**智能模式下整套 RGB 帧上传被直接跳过**（帧上传只在 PURE/BREATHE/TWINKLING/FADE 时进行，`:139-252`）。0x48 挡位灯与智能模式无关。

**0x44 全部帧（BLE，checksum=0x44+0x03+m）：**

| m | 含义【官方证据】 | BLE 帧 hex | HID 32B（BS1） |
|---|---|---|---|
| 0 | 关闭动态灯效 | `5A A5 44 03 00 47` | `01 5A A5 44 03 00 00 …00 47` |
| 1 | 最低温档（BS1 上抓包出现过） | `5A A5 44 03 01 48` | `01 5A A5 44 03 01 00 …00 48` |
| 2 | 次低温档（BS1 上抓包出现过） | `5A A5 44 03 02 49` | `01 5A A5 44 03 02 00 …00 49` |
| 3 | 高温档 | `5A A5 44 03 03 4A` | `01 5A A5 44 03 03 00 …00 4A` |
| 4 | 最高温档 | `5A A5 44 03 04 4B` | `01 5A A5 44 03 04 00 …00 4B` |
| 5 | 超频专用（仅超频挡显示时发） | `5A A5 44 03 05 4C` | `01 5A A5 44 03 05 00 …00 4C` |

> HID 布局：`[0]=0x01`、`[1..6]=5A A5 44 03 0m`（帧去校验）、`[6]=0x00` 覆盖掉原 CRC 位置（官方代码 `array[data.Length]=0`）、`[31]=0x48/49/4A/4B/47/4C`，其余 0。
> THRM 抓包记录也证实 BS1 真机上出现过 `5aa544030148` 与 `5aa544030249`（`第三方 THRM 仓库\scripts\bs1.md:269-270`，标注「动态模式/动态参数」）。

### 2.2 档位如何由温度决定（官方阈值）

**【官方证据】** `官方反编译源码\BLEServiceController\BLEServiceController.Service.Temperature\RGBIntelligentModeService.cs`：

- `:38-42` `Convert(RGBMode mode, double cpu, double gpu)`：`mode == RGBMode.INTELLIGENT ? (gpu < cpu ? cpuRange.Find(cpu) : gpuRange.Find(gpu)) : SHUTDOWN` —— **取 CPU/GPU 更热的那个，用各自的阈值表**。
- `:50-59` `Open()`：
  - CPU：`(0,MODE1) (60,MODE2) (85,MODE3) (90,MODE4)`
  - GPU：`(0,MODE1) (60,MODE2) (76,MODE3) (80,MODE4)`
- `:68-71` `ModeChanged() = CurrentMode != LastMode`；查表算法是 **floor 查表（无插值）**，`官方反编译源码\BLEServiceController\BLEServiceController.Algorithm\FuzzyDict.cs:7-40`。

| 温度（更热组件） | CPU 表 → 档 | GPU 表 → 档 |
|---|---|---|
| <60°C | MODE1 (m=1) | MODE1 (m=1) |
| 60–84°C | MODE2 (m=2) | 60–75°C → MODE2 |
| 85–89°C | MODE3 (m=3) | 76–79°C → MODE3 |
| ≥90°C | MODE4 (m=4) | ≥80°C → MODE4 |

> 例：CPU 62°C、GPU 58°C → 取 CPU 曲线且 62 落在 [60,85) → **m=2**，即 `5A A5 44 03 02 49`；若 CPU 62、GPU 63 → 取 GPU 曲线 63∈[60,76) → 也是 m=2。**无显式回差/滞回**（温度在 60 附近抖动会导致 0x44 1↔2 反复发，官方就是这样）。

### 2.3 颜色 / 动画 / 速率 / 亮度

**【官方证据】** 官方 app 在智能模式下**只发档位序号**，不携带任何颜色/速度/亮度参数：

- 智能模式 UI 直接隐藏颜色、亮度、速度控件（`BS1ConfigViewModel.cs:3235-3263`；`:3262` `NormalRGBComboBoxItemVisibility = Collapsed`），所以**亮度/速率不可调**。
- 智能模式下 RGB 帧上传被跳过（§2.1），因此颜色/动画完全由**固件内置动态模式**决定，app 无法自定义。
- 换档本身 = 换一个固件动画（越热档位越快/越红），不是 app 侧动画。

**【THRM 推测 / 仅 BS2Pro 固件逆向，BS1 需真机确认】** `第三方 THRM 仓库\docs\bs2pro-ota-ble-commands.md:568-630` 给出 0x44 各预设的固件实现细节（公共：亮度恒 100、`firstKeyframe=0`、预设号校验 1..5）：

| 档 | 底/主色 | 动画形态 | 关键参数 |
|---|---|---|---|
| 1 | 绿 `#3FFF3F` | 绿底 + 白光高光依次流过（流光） | lastKeyframe=3, transitionTicks=10 |
| 2 | 黄 `#FFFF00/#FFFF3F` | 同上、更快 | ticks=6 |
| 3 | 红 `#FF0000/#FF3F3F` | 同上、最快 | ticks=2 |
| 4 | 纯红 `#FF0000` | 常亮（两帧同色） | lastKeyframe=1, ticks=2 |
| 5 | 红→粉 | 三帧流动；或按配置字节 0x09/0x0A 为白/深蓝流光 | ticks=10 |

灯珠排布（1~3 档）：LED0=底色/中/白/中，LED1=中/白/中/底色，LED2=白/中/底色/中，LED3~5 重复；**温度越高流光越快**（`bs2pro-ota-ble-commands.md:568-624`）。THRM 默认温区 ≤70→档1、71–80→档2、>80→档3，回差 2°C（同文档 `:320-322`）——**这是 THRM 自己的温区，不是官方阈值**。

### 2.4 启动 / 切档 / 恢复时机

| 时机 | 官方行为 | 帧 |
|---|---|---|
| 进入智能转速 | 强制 `RGBMode=INTELLIGENT`（`BS1ConfigViewModel.cs:1362`）→ 开灯 → 下一/当前循环发一次当前档 0x44 | 0x46 01 → 0x44 0m |
| 每 500ms（页面打开） | 重算档位，**仅跨档时**发 0x44（`ModeChanged()` 判据） | 0x44 0m |
| 温度跨档 | 立刻换档（无回差） | 0x44 0m |
| 页面关闭 | 后台 1s 循环**只调转速不调灯**，灯效停在最后档位 | 无 |
| 退出智能 | 恢复 `LastNotSmartRGBMode`：下一次循环发 0x44 00 复位，再按原模式上传 RGB 帧 + 0x46 开关 | 0x44 00 → (0x46) → 0x41/47/43 |
| 关闭应用（BS1） | 只发 0x24 + 0x46 恢复开关；**不补发 0x44 00**（灯效停在当前档，设备掉电后丢失） | 0x24 02 26 → 0x46 |
| 重连（BS1） | 没有 0x44 重放；若设备未掉电则灯效还在；若掉电后重连，**要等下次跨档才恢复智能灯效**（官方缺陷） | 无 |
| 设备侧自行退出 SMART | `FromSmartForced2Top` 发 0x24，app UI 回到非智能 | 0x24 |

### 2.5 与「超频」显示的关系

0x44 的 m=5 被「超频挡显示」复用：`BS1ConfigViewModel.cs:3439-3502` 的 `SetFanSpeedDisplay` 在目标挡位为 MODE4 时起线程跑 `SetOverclockingRGBService`（`TrySendMsg(10,{5})` → `5A A5 44 03 05 4C`）。它与智能灯效共用 0x44，存在互相覆盖关系；BS1 只有 1~3 挡（MODE4 超频挡需快充，官方挡位 RPM 表中 BS1 第 4 列缺省，见 `docs/research/official-app-analysis.md:329,366`），实际不会触发。

---

## 3. 智能转速算法（配置文件 + 插值/周期/滞回）

### 3.1 配置文件结构与实测值

**【官方证据】** `官方反编译源码\mainapp\IntelligentThermalConfig.cs:12`：
`ConfigPath = Path.Combine(AppContext.BaseDirectory, "config", "bs", "intelligent_thermalv4.json")`。
实测安装目录 `C:\Program Files\FlydigiSpaceStation\config\bs\intelligent_thermalv4.json`（71,430 字节，UTF-8；PowerShell 默认编码读会中文乱码）：

```
coolerTypes:
  BS1: { minRPM:1000, maxRPM:2700, selectedMode:0,
         fanSpeedModes:[ 静音模式, 性能模式, 自定义模式 ] }
  BS2 / BS2Pro / BS2ProIP / None: ...
```
BS1 三项 `fanSpeedModes` 内容完全相同，每项：
```
powerMode: "5v"  maxRPM:2700 ; "9v" maxRPM:3000 ; "20v" maxRPM:3000
cpu = gpu = [(30,1300),(40,1300),(50,1700),(60,2100),(70,2400),(80,2700),(90,2700),(100,2700)]
```
→ **BS1 静音/性能/自定义三档没有差别**（至少出厂文件如此），三档只在 UI 上存在；5v 上限 2700，9v/20v 上限 3000。

### 3.2 温度 → RPM 计算链

**【官方证据】** 依次是：

1. `TemperatureService`（`官方反编译源码\BLEServiceController\BLEServiceController.Service.Temperature\TemperatureService.cs`）：LibreHardwareMonitor 刷新，CPU 取 **CPU Package**，GPU 取 **GPU Core**（NVIDIA→AMD→回退 CPU）。
2. `UpdateFanSpeedService.Run` → `FanSpeedModeService.UpdateCurve(deviceType)`：`ifss.DeviceType=deviceType` 后 `IntelligentFanSpeedService.UpdateCurve()`，内部：
   - `UpdateDeviceInfo`：`DeviceType=ConnectBLEDeviceType`；`ChargeMode=FastChargeMode`；`PowerMode = FastChargeMode switch { NONE→"5v", QC→"9v", PD→"20v", _→"5v" }`。
   - `GetSelectedMode(...)` 取 JSON 里该设备当前选择的曲线档（静音/性能/自定义）。
   - `GetTempSpeedPoints(text, selectedMode, PowerMode, "cpu"/"gpu")` 重建 `cpuRange/gpuRange`；空曲线 fallback = `(30,1300)(40,1300)(50,1300)(60,1600)(70,2000)(80,2700)(90,3600)(100,4000)`（`IntelligentThermalConfig.cs:639-657`）。
3. `FanSpeedModeService.Convert(cpu,gpu)`：`FanSpeedMode==STOP → 0`；若 `ChargeMode` 未取过则发查询并 `ifss.Reset()`（fallback 曲线）；然后 `IntelligentFanSpeedService.Convert`：
   - `gpu < cpu ? cpuRange.Find(cpu) : gpuRange.Find(gpu)`（**取更热组件**）。
4. `FanSpeedModeService.UpdateCurve` 每 500ms 重读一次 JSON ⇒ **改 JSON 立即生效**（`selectedMode` 也存在 JSON，不在 .fdg）。

**插值：无。** `FuzzyDict.Find` 是 floor 二分（`FuzzyDict.cs:7-40`）：取「≤ 当前温度的最大温度点」对应 RPM，没有线性插值，也没有平滑滤波。

**滞回：无显式滞回。** 官方靠两点避免频繁下发：① 曲线有平坦段（如 BS1 80–100°C 全 2700，30–40°C 全 1300）；② 0x21 只在 `num != lastConsultSpeed` 时发（`UpdateFanSpeedService.cs:113-116`，对比对象是 0xEF 报告的设备目标 RPM）。灯效则完全没有回差。

**采样/下发周期：** 页面打开 **500ms**（温度采样 + 0x21 + 0x44）；页面关闭后退化为 **1000ms** 后台循环，且只调转速，不更新灯光。

**是否按电源模式选曲线：是。** 快充模式取自 0xEF payload[0] bits5-6（`GetFastChargeModePulse.cs:17-21`；NONE/QC/PD），映射 5v/9v/20v 后选 `powerMode` 子节点的 `maxRPM + cpu/gpu 数组`。BS1 官方 UI 不提供快充/超频挡，设备通常上报 NONE → 走 `5v` 曲线（若上报 QC/PD 则用 9v/20v 曲线；BS1 实机待确认）。

**上限/钳位：** 智能调速路径**不做额外钳位**，最终值就是查表值（上限由 JSON 表本身保证）。`CurrentPowerModeMaxRPM` 只用于 UI 曲线编辑器的滑杆范围。

### 3.3 与「静音/性能/自定义」两档/三档的关系

- UI 下拉 `SelectedSmartModeIndex`（`BS1ConfigViewModel.cs:1983-2009`）只写 JSON 的 `selectedMode` 并调 `UpdateSelectedMode`，**不发任何设备命令**；下一个 500ms 循环因 `UpdateCurve` 重读 JSON 而生效。
- 官方 BS1 出厂配置三档曲线相同（§3.1），所以实际切换无观感差异；BS2 系列三档不同。
- 「自定义模式」在 UI 上就是可拖拽曲线（写回 JSON 的 cpu+gpu 两个数组）。

---

## 4. 官方 UI 交互与持久化 / 回读

### 4.1 UI

- 智能转速是一个开关（`SmartModeChecked`）+ 智能曲线卡片/「编辑曲线」按钮；开启后手动滑杆与挡位按钮被禁用，显示「智能」胶囊和目标 RPM。
- 灯光侧：智能模式下 RGB 模式下拉被强制为「智能(RGBMode.INTELLIGENT=4)」，颜色/亮度/速度控件隐藏（`BS1ConfigViewModel.cs:3235-3263`）。**用户无法在智能转速下选别的灯效**；退出智能后恢复开启前的灯效模式（`LastNotSmartRGBMode`）。
- 智能转速与「智能灯效」在官方是**同一个开关强绑定**的：开智能转速 ⇒ 灯效必为智能灯效。
- 页面上另有「静音/性能/自定义」曲线档选择（`SelectedSmartModeIndex`）、电源模式显示（`CurrentPowerMode` 5v/9v/20v）、挡位 1~4 RPM 设置（`HandleFanSpeedMode1..4Command`，写 0x26）、智能启停（0x0D）、断电自启（0x0C）——除智能启停/自启外都与本功能无关。

### 4.2 持久化（`BS1InputConfigCache.fdg`）

**【官方证据】** `官方反编译源码\Middleware\Middleware.Base\InputCollection.cs:8-106`（文件名常量 `BS1InputConfigCache.fdg`；实际路径 `%USERPROFILE%\Documents\FlyDigi\BS1InputConfigCache.fdg`，`docs/research/official-app-analysis.md:456,481`）。与本功能相关字段：

| 字段 | 含义 | 官方样本值 |
|---|---|---|
| `FanSpeedConfig.FanSpeedMode` | INTELLIGENT / MANUAL / STOP | 智能时 = 4（INTELLIGENT） |
| `SettingMode` | 风扇设置模式（SMART 时表示智能） | 4 |
| `FanSpeedType` | SMART / FIXED | 智能时 = SmartType |
| `RGBMode` | 灯光模式，智能时被强制为 `INTELLIGENT(4)` | 4 |
| `LastNotSmartRGBMode` | 进入智能前的灯效模式，退出时恢复 | 0 (PURE) |
| `IsLedOpen` | 灯开关 | true |
| `GearPositionLedSwitch` / `SmartStartStopMode` | 挡位灯 / 智能启停 | 与本功能无关 |
| `RGBSpeedMode`、`RGBConfig`、`TargetSpeed`、`Silent/Standard/Performance/TurboFanSpeed` | 普通 RGB / 固定挡 RPM 等 | — |

`selectedMode`（静音/性能/自定义）**不在 .fdg**，而在安装目录的 `intelligent_thermalv4.json` 里（`UpdateSelectedMode` 直接改 JSON）；因此不同机器/重装后档位可能不同。智能曲线点集同样只在 JSON 里。

### 4.3 设备回读

- `0xEF` 状态帧（`IsDeviceOpenPulse.cs:19-29`、`FanSpeedConsultDeviceModePulse.cs:17-22`、`FanSpeedConsultPulse.cs:17-22`、`GetFastChargeModePulse.cs:17-21` 共同解析）：
  - payload[0]：bit0 设备开/关（取反）、bits1-2 挡位、bits5-6 快充模式；
  - payload[1]：bit0 **SMART 生效**、bit1 断电自启、bits2-3 智能启停；
  - payload[2]：bit0 挡位灯、bit1 智能灯指示；
  - payload[3..4] 当前 RPM、payload[5..6] 目标 RPM（u16 LE）。
- `0x45` 查询灯光开关（`RGBConsultIsOnService`，ack 字节非零=开）。
- **设备不回报 0x44 当前档位**，也没有「查询智能灯效」命令；官方 app 靠本地 `RGBIntelligentModeService.CurrentMode` 记忆。跨进程/重连后无法得知设备当前动画档，这也是官方重连不补 0x44 的原因（无法确认）。

---

## 5. 与 bs1ctl（我方 Rust 实现）的差异清单

| # | 项 | 官方做法【官方证据】 | 我方现状 | 建议改动 |
|---|---|---|---|---|
| 1 | 智能光效 | 开智能转速即强制 `RGBMode=INTELLIGENT`：0x46 01 + 按温度 0x44 m(1..4) | **完全没有任何光效命令**（`bs1ctl\src\device.rs:281-343` 智能 tick 只 0x23/0x21；`protocol.rs` 定义了 0x44 常量但无构造器） | 新增 0x44 构造器与档位映射，接入智能 tick |
| 2 | 进入智能的灯开关 | 进入时必发 `0x46 01` | 不变灯；`cmd_set_rgb_enable` 只有 UI 手动开关用 | 进智能时先发 0x46 01，并持久化「进智能前的 rgb_on」 |
| 3 | 退出智能 | 0x24 + 0x44 00 复位 + 0x46 恢复上次开关 | 仅按 `last_mode` 恢复挡位/实时转速（`ui\mod.rs:1212-1228`、`device.rs:101-114`），不碰灯 | 退出时补 `0x44 00` + 恢复 rgb_on |
| 4 | 进入实时模式的条件 | 0xEF 已 SMART 则跳过 0x23；每次 tick 先查 0xEF 再决定 | 每次 tick 若 `!realtime` 就发 0x23（`device.rs:281-343`，用本地 realtime 标志） | 以 0xEF 的 SMART 位为准（或至少发送前查状态），避免重复 0x23 |
| 5 | 0x21 去重 | 目标 == 0xEF 报告的当前目标 RPM 时不发 | 用本地 deadband(100RPM) + APPLY_INTERVAL(1.5s) 限速（`smart.rs:157-181`） | 保留平滑/限速但默认对齐官方：500ms 周期、目标去重；deadband 可设 0 |
| 6 | 曲线算法 | floor 查表，取 CPU/GPU 更热者，按 CPU 表(0/60/85/90) 或 GPU 表(0/60/76/80) | 线性插值 + 指数平滑(SMOOTH_ALPHA=0.35) + 100RPM 滞回（`smart.rs:88-113,157-181`） | 至少增加「更热者」逻辑；档位表式曲线以兼容官方观感；平滑可保留为可选 |
| 7 | 默认曲线/上下限 | BS1 min 1000 / max 2700（5v），曲线 1300→2700 | 默认 min 800 / max 3500，曲线 1200→3500（`smart.rs:9-27`） | 按官方 BS1 5v 曲线做默认值；上限建议 2700 |
| 8 | 电源模式 | 0xEF bits5-6 → 5v/9v/20v 选曲线，9v/20v 上限 3000 | 完全忽略，单一曲线 | BS1 恒 5v 可不做，但建议预留字段并在 0xEF 解析中保留 |
| 9 | 「静音/性能/自定义」 | 三档存 JSON（`selectedMode`），发命令仅 0x44/0x21 无档位命令 | 只有单条曲线 | 可选：UI 增加档位预设（BS1 三档同值，意义有限） |
| 10 | 灯效档位无回读 | 无查询命令，本地记忆 CurrentMode | 无此需求 | 本地持久化「上次档位」即可；重连后建议强制重发 0x44（官方 BS1 的缺陷） |
| 11 | 关闭应用 | BS1 只 0x24 + 0x46 恢复；不补 0x44 00 | 退出发 `cmd_exit_realtime`（0x24）后可加 0x44 00 | 建议我方更完整：0x24 + 0x44 00 + 恢复 rgb_on |
| 12 | 温度源 | LibreHardwareMonitor CPU Package / GPU Core | PDH ACPI 热区最大值 / NVML（`sensors.rs:1-6`） | 可保留（数据源近似，但 NVML 与 LHM GPU Core 基本一致） |
| 13 | 0 RPM 起转「kick」 | 官方无特殊处理（官方智能循环从低速起可能停转） | 无 | 参考 THRM：0x23 后先发 `0x08` 固定挡位、~450ms 后发 `0x21 max(target,1700)`，再回到正常目标；可显著改善低转速停转问题【THRM 推测】 |

---

## 6. 建议实现方案（可直接落地）

### 6.1 状态与命令

```text
SmartLightState { enabled: bool, current_mode: 0..4, last_mode: 0..4 }
持久化：smart_light_enabled（默认 true）、last_not_smart_rgb_on、smart_light_mode（可选）
```

- 智能模式开启时：
  1. 记录 `last_not_smart_rgb_on = rgb_on`；
  2. `0x46 01`（若原本关灯也强制开）；
  3. `0x23`（若 0xEF SMART 位为 0）；
  4. `mode = map_light(cpu, gpu)`；若 `mode != current` → `0x44 0m`；
  5. `0x21 rpm`（若与 0xEF 目标不同）。
- 智能模式每 tick：先算 `mode`，跨档才发 0x44；`0x21` 去重。
- 智能模式关闭时：`0x24` → `0x44 00` → 恢复 `0x46 last_not_smart_rgb_on` → 恢复 last_mode（挡位/实时转速）。
- 断连重连后：若智能开启，**强制重发** 0x23 + 0x44（不信任设备侧状态）。
- 灯效映射（官方 BS1 阈值）：

```text
fn light_mode(cpu: f32, gpu: f32) -> u8 {
    let (t, table) = if gpu < cpu { (cpu, [60.0, 85.0, 90.0]) } else { (gpu, [60.0, 76.0, 80.0]) };
    if t < table[0] { 1 } else if t < table[1] { 2 } else if t < table[2] { 3 } else { 4 }
}
```

- 建议增加 1~2°C 回差（比官方更稳，属改进；官方无回差，温度抖动会反复换档）。
- 保留「智能灯效开关」（默认开）：官方强绑定，但用户可能想关灯；关闭则只调速不发 0x44/0x46。

### 6.2 字节序（BS1，BLE 直接写 FFF2；HID 按 §0 封装）

```text
开灯         5A A5 46 03 01 4A
关灯         5A A5 46 03 00 49
进实时       5A A5 23 02 25
退实时       5A A5 24 02 26
灯效关闭     5A A5 44 03 00 47
灯效档1..4   5A A5 44 03 01 48 / 5A A5 44 03 02 49 / 5A A5 44 03 03 4A / 5A A5 44 03 04 4B
设转速       5A A5 21 04 <rpm_lo> <rpm_hi> <sum>   （sum=0x21+0x04+lo+hi）
示例 1300RPM 5A A5 21 04 14 05 3E
```

### 6.3 验收要点

1. 开智能后灯效档随 CPU/GPU 更热者变化：<60 → m=1；60+ → m=2（GPU 76+ → m=3，CPU 85+ → m=3；GPU 80+/CPU 90+ → m=4）。
2. 退出智能：灯恢复进入前的开关状态且动态灯效关闭（0x44 00）。
3. 智能模式下不与 0x41/0x42/0x43/0x47/0x48 冲突（我方无需上传 RGB 帧）。
4. 断连重连后 5s 内 0x44 自动重发。
5. BLE 与 HID 两种传输下字节一致（HID 32B 封装按 §0）。

---

## 7. 局限与待真机验证

1. **BS1 上 0x44 m=1..4 的具体颜色/动画未验证**：官方 app 只发序号；THRM 的预设内容来自 BS2Pro CH591 固件逆向（`第三方 THRM 仓库\docs\bs2pro-ota-ble-commands.md:568-630`），BS1 灯珠数/动画是否一致需实测（逐档发 0x44 并录像）。
2. 官方 BS1 的 0x23 ack 成功码为 1 或 3（`FanSpeedStartSmartService.cs:14-25`），0x24 成功码为「非 3」；0x44/0x46 为 ack[0]==1，失败会重试 10 次（0x44 不支持时可能刷屏）——我方建议发一次、失败只记日志，不重试 10 次。
3. 官方 app 0x44 与 0x23 由不同线程发出，实际设备上的时序存在竞态；我方固定顺序更稳。
4. BS1 是否支持 0x44 m=5（超频）未验证；不要主动使用。
5. `9v/20v` 曲线对 BS1 是否可能生效未知（BS1 官方 UI 不提供快充/超频挡，0xEF 快充位通常为 NONE）；默认按 5v 处理。

---

## 附录 A：命令字节速查

| 命令 | 帧（含 CRC） | 备注 |
|---|---|---|
| 0x08 固定挡位 n | `5A A5 08 03 0n 0B+n`（n=1..4 → 0C..0F） | 与抓包 `5aa50803010c` 一致 |
| 0x0C 断电自启 | `5A A5 0C 03 01 10` / 关 `…00 0F` | — |
| 0x0D 智能启停 | `5A A5 0D 03 0v (0x10+v)` | 与本功能无关 |
| 0x21 实时转速 | `5A A5 21 04 lo hi (0x25+lo+hi)` | 例 1300RPM：`5A A5 21 04 14 05 3E` |
| 0x23 进实时 | `5A A5 23 02 25` | ack 1/3 成功 |
| 0x24 退实时 | `5A A5 24 02 26` | ack≠3 成功 |
| 0x26 挡位 RPM | `5A A5 26 05 <idx0..3> lo hi crc` | 手动挡位自定义，智能不用 |
| 0x44 智能灯效 | `5A A5 44 03 0m (0x47+m)` | m=0..5，见 §2.1 |
| 0x45 查灯开关 | `5A A5 45 02 47` | ack 非零=开 |
| 0x46 灯开关 | `5A A5 46 03 01 4A` / `…00 49` | — |
| 0x48 挡位灯 | `5A A5 48 03 01 4C` / `…00 4B` | 智能不用 |

HID 封装规则（BS1）：32 字节 = `[0]=0x01` + `帧[0..n-2]` + `0x00` + 补零至 `[31]=帧[n-1]`（即 CRC）。

## 附录 B：关键证据索引

- 进入/退出/循环：`官方反编译源码\mainapp\BS1ConfigViewModel.cs:1340-1409`、`:2457`、`:2592-2697`、`:2672-2681`、`:2809-2831`、`:2749-2802`、`:3115-3145`、`:3230-3263`、`:3313-3332`、`:3419-3502`。
- 调速服务：`官方反编译源码\BLEServiceController\BLEServiceController.Service\UpdateFanSpeedService.cs:69-119`；`FanSpeedPrepareService.cs:34-42`；`FanSpeedStartSmartService.cs:14-25`；`FanSpeedEndSmartService.cs:13-22`；`FanSpeedSettingService.cs`（0x21）；`FanSpeedModeService.cs`（Convert/UpdateCurve）。
- 灯效：`UpdateRGBIntelligentModeService.cs:71-119`；`RGBIntelligentModeService.cs:17-71`；`RGBSetIntelligentModeService.cs:13-16`；`SetOverclockingRGBService.cs:14-17`；`RGBSetOnService.cs:17-21` / `RGBSetOffService.cs:17-21`；`FuzzyDict.cs:7-40`。
- 协议/传输：`ProtocolBase.cs:25-86`；`BLEOptions.cs`；`HIDClient.cs:327-355`；`BLEServiceBase.cs:48-157`；`ServiceFactory.cs:42-74`。
- 0xEF 解析：`FanSpeedConsultDeviceModePulse.cs:17-22`；`FanSpeedConsultPulse.cs:17-22`；`IsDeviceOpenPulse.cs:19-29`；`GetFastChargeModePulse.cs:17-21`。
- 曲线配置：`官方反编译源码\mainapp\IntelligentThermalConfig.cs:12,35,603-717`；`官方反编译源码\BLEServiceController\BLEServiceController.Service.Temperature\IntelligentFanSpeedService.cs`；`TemperatureService.cs:36-49`。
- 持久化：`官方反编译源码\Middleware\Middleware.Base\InputCollection.cs:8-106`。
- 汇总可参考：`docs/research/official-app-analysis.md:240-260,342-355,383-433,436-475,479-499,505-524`。
- THRM：`第三方 THRM 仓库\docs\bs2pro-ota-ble-commands.md:173,319-330,481-523,568-630`；`internal\device\rgb.go:41-42,439-572`；`coreapp\monitoring_tick.go:318-334`；`coreapp\config_control.go:527-533`；`scripts\bs1.md:260-276`；`internal\device\bs1_hid.go:16-34,66-91`。
- 我方：`bs1ctl\src\smart.rs:1-181`；`bs1ctl\src\device.rs:16-24,80-180,224-400`；`bs1ctl\src\protocol.rs:17-312`；`bs1ctl\src\ui\mod.rs:63-64,824-840,965-1072,1166-1246`；`bs1ctl\src\sensors.rs:1-6`；`bs1ctl\src\config.rs:12-107`。
