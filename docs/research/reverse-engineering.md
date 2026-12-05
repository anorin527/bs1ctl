# 逆向分析方法

本文记录 `bs1ctl` 在还原飞智散热器协议时实际使用的分析方法：如何从官方客户端里取事实、
如何用第三方实现交叉验证、以及如何用真机把结论钉死。文中的命令均可复制执行（路径按需替换）。

> 分析对象是对本地安装的官方客户端做静态反编译与真机行为观察，仅用于互操作性。
> 不把反编译产物、官方二进制或配置资源提交进本仓库；`analysis/` 目录只存在于分析者本地。
> 结论汇总见 [official-app-analysis.md](official-app-analysis.md)，协议细节见 [docs/PROTOCOL.md](../PROTOCOL.md)。

## 目录

- [1. 总流程](#1-总流程)
- [2. 静态分析：ILSpy 9.1 CLI](#2-静态分析ilspy-91-cli)
  - [2.1 工具准备](#21-工具准备)
  - [2.2 反编译程序集](#22-反编译程序集)
  - [2.3 类型清单与单类型反编译](#23-类型清单与单类型反编译)
  - [2.4 从 UI 追到协议层的阅读顺序](#24-从-ui-追到协议层的阅读顺序)
- [3. 字符串提取：strings_dump.py](#3-字符串提取strings_dumppy)
- [4. 配置与常量核对](#4-配置与常量核对)
- [5. 第三方实现交叉验证：THRM](#5-第三方实现交叉验证thrm)
- [6. 真机抓包与实机对照](#6-真机抓包与实机对照)
- [7. 证据可信度与冲突处理](#7-证据可信度与冲突处理)
- [8. 常见问题](#8-常见问题)

## 1. 总流程

一次完整的逆向验证按以下顺序进行，越靠前成本越低、覆盖越广：

```text
安装目录/程序集清单
   │  ① 静态反编译（ILSpy）：协议类、服务编排、配置模型
   ▼
候选帧格式 / 命令表 / 状态位域 / 温控算法
   │  ② 字符串提取：确认类名、配置键、错误路径
   │  ③ 第三方实现交叉验证（THRM）：找差异、补语义
   ▼
待验证假设清单（哪些命令必需、哪些位域含义不确定）
   │  ④ 真机只读探测（--probe）：连接、读版本/ID、解析 0xEF
   │  ⑤ 真机写入自检（--selftest）：挡位、实时转速、灯光、自启，逐条对照回包
   ▼
协议文档 + 单元测试 + 已知差异清单
```

原则：**能用静态代码确认的，不靠猜；必须上真机的，先只读后写入。**

## 2. 静态分析：ILSpy 9.1 CLI

官方客户端是 .NET 6 WPF 应用，程序集未做强混淆。使用 ILSpy 的命令行工具
`ilspycmd` 可以批量反编译成可读的 C# 工程。

### 2.1 工具准备

本机只有 .NET **运行时**（`Microsoft.NETCore.App 8.0.x`），没有 .NET SDK，
因此不装 `dotnet tool`，而是直接下载 `ilspycmd` 的 NuGet 包，用它自带的
`tools/net8.0/any/ilspycmd.dll` 以框架依赖方式运行：

```powershell
# 方式一：有 nuget 访问能力时，用 Python urllib 下载（Windows schannel 在受限环境会报
# SEC_E_NO_CREDENTIALS，curl/Invoke-WebRequest/git 都不可用，Python 的 OpenSSL 栈通常可用）
python -c "import urllib.request; urllib.request.urlretrieve('https://www.nuget.org/api/v2/package/ilspycmd/9.1.0.7988', 'ilspycmd.nupkg')"
Expand-Archive .\ilspycmd.nupkg -DestinationPath .\ilspycmd91 -Force

# 方式二：已有 .NET SDK 时
# dotnet tool install --global ilspycmd --version 9.1.0.7988

$il = "$PWD\ilspycmd91\tools\net8.0\any\ilspycmd.dll"
dotnet $il --version
# ilspycmd: 9.1.0.7988
# ICSharpCode.Decompiler: 9.1.0.7988
```

`ilspycmd` 9.1 面向 `net8.0`；Windows 上需安装 .NET 8 运行时（官方客户端自带的 .NET 6
运行时不够，这一点很容易踩坑）。

### 2.2 反编译程序集

官方客户端默认安装在 `C:\Program Files\FlydigiSpaceStation`。用 `-p`（工程模式）输出到
本地 `analysis/decomp/<组件名>/`，并用 `-r` 指定同目录作为依赖解析路径（否则引用类型会显示不全）：

```powershell
$app = 'C:\Program Files\FlydigiSpaceStation'
$il  = "$PWD\ilspycmd91\tools\net8.0\any\ilspycmd.dll"

# 散热器核心服务层与传输层（体积小、优先看）
dotnet $il -p -o analysis\decomp\BLEServiceController -r $app "$app\BLEServiceController.dll"
dotnet $il -p -o analysis\decomp\LibBLE             -r $app "$app\LibBLE.dll"
dotnet $il -p -o analysis\decomp\LibHID             -r $app "$app\LibHID.dll"
dotnet $il -p -o analysis\decomp\LibTemperatureSensor -r $app "$app\LibTemperatureSensor.dll"
dotnet $il -p -o analysis\decomp\Middleware         -r $app "$app\Middleware.dll"
dotnet $il -p -o analysis\decomp\Util               -r $app "$app\Util.dll"

# 主程序集 58.5 MB：类多、反编译慢，只需要关心的类型也可以先列清单再按需反编译
dotnet $il -p -o analysis\decomp\mainapp -r $app "$app\FlydigiSpaceStation.dll"
```

`-p` 工程模式会按命名空间生成目录（例如 `BLEServiceController.Protocol/`、
`BLEServiceController.Service.BLE.FanSpeed/`），比单文件输出更容易按模块阅读。

### 2.3 类型清单与单类型反编译

先列类型清单，能快速看清模块边界：

```powershell
$app = 'C:\Program Files\FlydigiSpaceStation'
$il  = "$PWD\ilspycmd91\tools\net8.0\any\ilspycmd.dll"
New-Item -ItemType Directory -Force analysis\out | Out-Null

# 列出所有类（c=class；i=interface / s=struct / d=delegate / e=enum）
dotnet $il -l c -r $app "$app\BLEServiceController.dll" > analysis\out\bleservice_classes.txt
dotnet $il -l c -r $app "$app\FlydigiSpaceStation.dll"  > analysis\out\types.txt
```

只想看某个类型时，不需要整包反编译：

```powershell
# 反编译单个类型到 stdout
dotnet $il -r $app -t 'BLEServiceController.Service.UpdateFanSpeedService' "$app\BLEServiceController.dll"

# 只看 IL（交叉确认某个方法到底做了几次 P/Invoke、有无隐式转换时很有用）
dotnet $il -r $app -il -t 'BLEServiceController.Protocol.ProtocolBase' "$app\BLEServiceController.dll"
```

`-l c` 的输出里，`BLEServiceController.Protocol.*` 是协议类，`...Service.BLE.FanSpeed.*`
是风扇服务，`...Service.Temperature.*` 是温控算法——模块划分一目了然。

### 2.4 从 UI 追到协议层的阅读顺序

1. **入口与编排**：`mainapp` 里的 `MainWindowViewModel` / `BS1ConfigViewModel`，
   找到 `ServiceFactory` 的创建与 `StartService()`/`LoopTask()`；
2. **服务注册与分发**：`BLEServiceController.ServiceFactory`、`ServiceCollection`、
   `ConnectWayGlobal`，理解服务按类型名查找、按 `Run(ref output)` 执行的模式；
3. **传输层**：`LibBLE` 的 `BLEClient`（WCH P/Invoke、通知分发）、`LibHID` 的 `HIDClient`
   （32 字节报文、Report ID、0x5A 重同步）；
4. **协议层**：`BLEServiceController.Protocol` 下每个命令类（构造负载、`callbackLength`、
   `Unpackage`），以及 `CrcUtil` 的加法校验和；
5. **状态解码**：`...Service.BLE.System.*Pulse`、`...Service.BLE.FanSpeed.*Pulse`
   里对 `0xEF` 帧各字节的位运算；
6. **业务逻辑**：`UpdateFanSpeedService`（智能循环）、`UpdateRGBConfigService`（灯光上传）、
   `UpdateRGBIntelligentModeService`、`Temperature` 目录下的曲线查表实现；
7. **配置模型**：`IntelligentThermalConfig`、`Middleware.Base.Struct.*` 枚举。

> 反编译代码只用于「读事实」，不抄进本仓库。文档里只保留协议常量、类/方法名与行为描述。

## 3. 字符串提取：strings_dump.py

反编译之前或遇到类型名被裁掉时，先用本地分析脚本 `strings_dump.py`（脚本位于分析工作区，
不随仓库发布；下文用 `$tools` 指代其所在目录）从二进制里提取字符串，快速定位关键词。
它同时支持 ASCII 与 UTF-16LE：

```powershell
$tools = '<分析工作区>\tools'                    # 本地脚本目录，不入库
$app   = 'C:\Program Files\FlydigiSpaceStation'

# 在官方主程序集里找散热器相关类型/键名
python "$tools\strings_dump.py" "$app\FlydigiSpaceStation.dll" `
    --kw "FanSpeed|BS1|Cooler|Intelligent|NamedPipe" --min-len 6 --out analysis\out\mainapp_strings.txt

# 在服务层里找协议类名、错误文案、管道名
python "$tools\strings_dump.py" "$app\BLEServiceController.dll" `
    --kw "Service|Pulse|Protocol|0x|BLEDevice" --out analysis\out\ble_strings.txt

# 不去重全量导出（用于 diff 两个版本的二进制）
python "$tools\strings_dump.py" "$app\LibBLE.dll" --dump-raw --out analysis\out\libble_all.txt
```

输出每行 `偏移 类型 文本`（`A`=ASCII，`U`=UTF-16LE），偏移能帮助回查二进制位置。
这步的典型收获：确认服务名字符串（`UpdateFanSpeedService`、`SetFanSpeedMenualModeService`）、
命名管道名、配置文件路径、以及 PDB 里的原始构建路径（可确认官方代码组织方式）。

## 4. 配置与常量核对

协议常量不只在代码里，随包的配置文件同样是一手证据：

```powershell
# BLE 服务/特征 UUID、重试参数
Get-Content 'C:\Program Files\FlydigiSpaceStation\BLEConfig.fdg'
Get-Content 'C:\Program Files\FlydigiSpaceStation\BLEConfigV2.fdg'

# 智能温控曲线（71 KB JSON，含全部机型 × 模式 × 供电模式的曲线点）
python -c "import json;d=json.load(open(r'C:\Program Files\FlydigiSpaceStation\config\bs\intelligent_thermalv4.json',encoding='utf-8'));print(json.dumps({k:v.get('name') for k,v in d['coolerTypes'].items()},ensure_ascii=False,indent=2))"
```

主机侧的运行时配置（用户意图）在
`%USERPROFILE%\Documents\FlyDigi\BS1InputConfigCache.fdg`，可以直接用文本编辑器查看；
其中 `MacAddress` 等个人标识字段在写文档/截图前必须脱敏。

## 5. 第三方实现交叉验证：THRM

[TIANLI0/THRM](https://github.com/TIANLI0/THRM)（MIT）是飞智 BS 系列的 Go 开源实现，
它的命令表来自真机观察与固件行为，能和官方客户端的反编译结论互相印证：

- `internal/deviceproto/protocol.go`：帧头、长度、加法校验和（`Checksum`/`BuildFrame`）；
- `internal/deviceproto/commands.go`：命令 id 与负载语义；
- `internal/device/device.go`：实时模式进入/退出、0 转速时的「踢一下」起转逻辑；
- `scripts/bs1.md`、`scripts/ble_data.md`：真实 ATT 写入/通知抓包；
- `docs/bs2pro-ota-ble-commands.md`：固件 OTA 协议（本项目不实现）。

交叉验证的用法是「**对同一事实找两个独立来源**」：官方反编译给出某命令的构造方式，
THRM 给出它在真机上收到的回包/语义；两者一致才高置信度写进协议文档。
若冲突，以官方反编译为准，并把差异列为未决问题（例如 `0xEF` 的 P0 高半字节语义、
BS1 走 HID 时的 ASCII 挡位编码）。

```powershell
git clone https://github.com/TIANLI0/THRM.git analysis\downloads\THRM
git -C analysis\downloads\THRM log -1 --oneline
```

> 本次分析使用的快照：`nightly-20261129`（commit `b9787fd`）。THRM 是活跃项目，
> 命令表可能随固件更新变化，引用时请记录使用的 commit。

## 6. 真机抓包与实机对照

静态分析 + 第三方实现的结论必须回到真机验证。分三层，从只读到写入：

**① 第三方抓包对照（最安全）**

THRM 仓库的 `scripts/bs1.md` 等文件是真实设备的 ATT 抓包文本（Wireshark 导出）。
用它们核对「我们算出来的帧」与「真机上实际发出的帧」是否一致，例如：

- 切静音挡（`0x08` + `01`）计算帧 `5A A5 08 03 01 0C`，抓包中对应 ATT Write Command 的值一致；
- 切标准挡（`0x08` + `02`）计算帧 `5A A5 08 03 02 0D`，同样一致。

这也确认了 BLE 写入是 **Write Command（Write Without Response，ATT opcode 0x52）**，
以及帧的校验和算法正确。

**② 本机只读探测（`bs1ctl --probe`）**

在真实 BS1 上运行程序自带的只读探测（不开界面、不做写入，约 10 秒，结果写入
`%TEMP%\bs1ctl-probe.log`）：

```powershell
.\bs1ctl.exe --probe
Get-Content "$env:TEMP\bs1ctl-probe.log"
```

对照点：能否扫描/连接、固件版本回包、设备 ID、`0xEF` 状态帧的字段解析是否与预期一致。
只读阶段就能发现大部分「字段错位/字节序错误」问题。

**③ 写入自检（`bs1ctl --selftest`）**

在只读基础上做一轮真实写入并复原：固定挡位 → 实时转速 → 灯光 → 自启 → 复原。
**会真实转动风扇**，只在确认设备无人使用时执行：

```powershell
.\bs1ctl.exe --selftest
Get-Content "$env:TEMP\bs1ctl-probe.log"
```

每次写入都要核对「命令 ack」与「随后 `0xEF` 状态推送」两处：
ack 证明设备接受，状态推送证明设备状态真的变了。两者都通过才算验证完成。

**④ 异常路径验证**

- 断开连接/设备休眠后，观察状态推送停止与重连行为（官方看门狗 2500 ms，本程序按实测放宽）；
- 在固定挡位模式下误发 `0x23` 会把设备踢进实时模式（风扇掉到 0 转速），必须验证恢复路径；
- 确认退出时发 `0x24` 能把风扇交还固件。

真机实测记录见 [docs/PROTOCOL.md §6](../PROTOCOL.md)。

## 7. 证据可信度与冲突处理

本系列文档统一用以下标记标注证据来源，可信度从高到低：

| 顺序 | 标记 | 来源 | 说明 |
|---|---|---|---|
| 1 | `[DEC]` | 官方二进制反编译 | 最高：代码就是官方实现事实；命名与分支都可查 |
| 2 | `[CFG]` | 官方随包配置 | 高：官方数据，但可能因版本/机型变化 |
| 3 | `[THRM]` | 第三方开源实现（MIT） | 参考：用于补足语义与抓包，可能有解释偏差 |
| 4 | `[OBS]` | 真机抓包/实测 | 用于最终互操作确认；样本与固件版本有限 |

使用规则：

1. 任何一条结论至少要有 `[DEC]` 或 `[THRM]+[OBS]` 双重支撑才写进协议文档；
2. 来源冲突时以 `[DEC]` 为准，并把差异与另一种解释记入「未决问题」；
3. 真机观察到的行为如果与代码矛盾，先怀疑观察条件（固件版本、通道、时序、抓包丢失），
   不能直接反推代码错误；
4. 所有结论标注分析时的**客户端版本号与设备机型/固件版本**，避免跨版本误用。

## 8. 常见问题

- **ILSpy 反编译出现大量 `?` / 缺类型**：`-r` 没指向程序集所在目录，或缺少 .NET 8 运行时。
- **NuGet / crates.io 下载报 `SEC_E_NO_CREDENTIALS`**：Windows schannel 在受限环境中拿不到凭据。
  改用 Python `urllib` 下载（分析工作区里有现成下载脚本），不要反复重试 curl / Invoke-WebRequest。
- **主程序集反编译很慢/很占内存**：58.5 MB、类型极多。先 `-l c` 列清单，再用 `-t` 单类型按需看，
  不要一上来就开工程模式。
- **抓包里的帧与计算值差一个字节**：先确认通道（BLE 帧不带 Report ID，HID 输入报文带 Report ID 前缀），
  再确认是否把 HID 的 32 字节封装误当成协议帧。
- **反编译产物误提交**：`analysis/` 只应留在本地；分析脚本不随仓库发布，仓库里不放反编译结果。
