# 便携 Rust 构建环境与离线依赖

`bs1ctl` 的目标环境是一台**没有安装 Visual Studio / MSVC 构建工具、也没有 .NET SDK** 的
Windows 机器，而且网络出口受限（Windows schannel 拿不到凭据）。为了仍然能构建只依赖
`windows` crate 的 Rust 程序，本项目采用了一套完全便携、可离线复现的构建方案：

- **编译器**：从 `static.rust-lang.org` 下载的 `rustc`/`cargo`/`rust-std`/`rust-mingw`
  组件，目标三元组 `x86_64-pc-windows-gnu`（不是 MSVC）；
- **链接器**：便携版 w64devkit（GCC + binutils），并修复其缺少 `libgcc_eh.a` 的问题；
- **依赖**：把 crate 全部 vendor 到仓库本地的目录源，`cargo build --offline` 完全不访问网络。

本文记录这套环境如何搭建、如何验证、以及踩过的坑，命令均可复制（约 15 分钟可复现）。
分析类工具的方法见 [reverse-engineering.md](reverse-engineering.md)，
客户端行为结论见 [official-app-analysis.md](official-app-analysis.md)。

## 目录

- [1. 目录布局与前提](#1-目录布局与前提)
- [2. 便携 Rust 工具链](#2-便携-rust-工具链)
  - [2.1 组件与版本](#21-组件与版本)
  - [2.2 一键安装：bootstrap_rust.py](#22-一键安装bootstrap_rustpy)
  - [2.3 修复 `-lgcc_eh` 链接错误](#23-修复--lgcc_eh-链接错误)
  - [2.4 激活与验证](#24-激活与验证)
- [3. 离线 cargo vendor](#3-离线-cargo-vendor)
  - [3.1 为什么必须 vendor](#31-为什么必须-vendor)
  - [3.2 vendor_deps.py 做了什么](#32-vendor_depspy-做了什么)
  - [3.3 目录源配置与相对路径锚点](#33-目录源配置与相对路径锚点)
  - [3.4 `.cargo-checksum.json`](#34-cargo-checksumjson)
  - [3.5 生成与验证](#35-生成与验证)
- [4. 网络限制：schannel 与 Python urllib](#4-网络限制schannel-与-python-urllib)
- [5. 常见问题](#5-常见问题)
- [6. 从零复现清单](#6-从零复现清单)

## 1. 目录布局与前提

所有生成物都放在分析工作区根目录（下文用 `$root` 表示，例如 `<你检出仓库的目录>`）下；
分析脚本只在本地使用，不随仓库发布：

```text
$root\
├─ toolchain\                  # 便携工具链（本地生成，被 .gitignore 忽略）
│  ├─ rust\                    #   rustc/cargo/rust-std/rust-mingw（sysroot）
│  ├─ w64devkit\               #   GCC/binutils（链接器）
│  ├─ _downloads\              #   下载缓存（可断点续传）
│  └─ reports\                 #   bootstrap_rust.py 的运行报告
├─ vendor\                     # vendored crates（本地生成，被 .gitignore 忽略）
├─ vendor-cache\               # .crate 文件与稀疏索引缓存（本地生成）
├─ tools\                      # 本地分析脚本（bootstrap_rust.py / vendor_deps.py 等）
└─ .cargo\config.toml          # 目录源 + offline 配置（由构建脚本/手工生成）
```

前提：

- Windows 10/11 x64，PowerShell 5.1 即可，不需要管理员权限、不需要安装 rustup；
- Python 3.11+（脚本用到 `tomllib`），无需第三方包（截图脱敏脚本需要 Pillow，属例外）；
- 磁盘空间：工具链约 1.3 GB、vendor 约 112 MiB，另留出 `target/` 的空间；
- 构建主机没有 MSVC 也没关系——这是选择 GNU target 的唯一原因。

> 与 `bs1ctl` 源码仓库的集成方式（`build.ps1` 等）由项目自身维护；本文只描述
> 工具链与依赖这两块可独立复现的基础设施。

## 2. 便携 Rust 工具链

### 2.1 组件与版本

用官方 **static.rust-lang.org 的 tarball**（`rustc`/`cargo`/`rust-std`/`rust-mingw`
四件套），解压到 `$root\toolchain\rust`，不使用 rustup：

| 组件 | 版本 | 来源 |
|---|---|---|
| rustc | `rustc 1.100.1 (20ddd0171 2026-11-25)` | static.rust-lang.org stable 2026-11-27 |
| cargo | `cargo 1.100.1 (3acc79c0c 2026-11-05)` | static.rust-lang.org |
| rust-std | `x86_64-pc-windows-gnu` | static.rust-lang.org |
| w64devkit | `v2.12.0`（GCC 16.2.0、binutils 2.47） | github.com/skeeto/w64devkit |

Rust 组件 SHA-256（下载时校验，来自官方 channel manifest）：

```text
rustc-1.100.1-x86_64-pc-windows-gnu.tar.xz      d22d212fae56034ed225dc690816add8c5c66e79ef9b1bf2099487abec7a7e35
cargo-1.100.1-x86_64-pc-windows-gnu.tar.xz      bd14749fe374b07fec634468ca97030abe0fbe881ac5bbee4b526ece1a17d09c
rust-std-1.100.1-x86_64-pc-windows-gnu.tar.xz   3a0f58898d137dd68c8cfc3533989914420d7f4135cde62fbefec2d9a83058d6
rust-mingw-1.100.1-x86_64-pc-windows-gnu.tar.xz 57952de9d26e918229a67875aac81729e18932592af6c21a2de1224594da63a6

w64devkit-x64-2.12.0.7z.exe                      1d4842404cc394b15e49978707e8995c8ba29da366bcd2c34561381ddd556d5e (66.3 MiB)
```

下载地址形如
`https://static.rust-lang.org/dist/2026-11-27/rustc-1.100.1-x86_64-pc-windows-gnu.tar.xz`。
**必须按版本固定日期路径**，stable 别名会随渠道更新变化。

### 2.2 一键安装：bootstrap_rust.py

分析工作区里的 `bootstrap_rust.py`（本地脚本，不随仓库发布；下文用 `$tools` 指代它所在的
`tools` 目录）完成「下载 → SHA-256 校验 → 解压 → 安装 → 打补丁 → 验证」全流程，
幂等、可重复执行：

```powershell
$tools = '<分析工作区>\tools'   # 本地脚本目录，仅存在于分析环境

# 安装（已安装则直接跳过；缺失组件才下载）
python "$tools\bootstrap_rust.py"

# 强制从缓存归档重新解压安装（需确保没有其他 cargo/rustc 正在使用 toolchain\）
python "$tools\bootstrap_rust.py" --force

# 只检查、不安装
python "$tools\bootstrap_rust.py" --check
```

脚本行为要点：

- 解压/安装到 `$root\toolchain\rust` 与 `$root\toolchain\w64devkit`；
- 用 marker 文件 `toolchain\rust\.bootstrap.json`、`toolchain\w64devkit\.bootstrap.json`
  记录版本，重复运行时跳过已完成部分；
- 下载缓存在 `$root\toolchain\_downloads`，支持 `.part` 断点续传、多轮重试与镜像回退
  （`static.rust-lang.org`、`rsproxy.cn`、`mirrors.ustc.edu.cn`）；
- 运行报告写到 `$root\toolchain\reports\`，包含版本、路径、SHA-256 与验证结果；
- `--force` 会重命名替换目录，若有 cargo/rustc 正占用 `toolchain\` 会失败并提示。

### 2.3 修复 `-lgcc_eh` 链接错误

rustc 的 `x86_64-pc-windows-gnu` 链接步骤总是向链接器传 `-lgcc_eh`，但 w64devkit 2.12.0
的 GCC 16.2.0 只带 `libgcc.a`，没有 `libgcc_eh.a`，于是所有链接都会失败：

```text
ld.exe: cannot find -lgcc_eh
```

修法：从 Rust 自带的 `rust-mingw` 组件里复制兼容的 `libgcc_eh.a` 到 GCC 的库目录。
两个位置都用「实际探测」得到，不要写死路径：

```powershell
$env:PATH = "$root\toolchain\rust\bin;$root\toolchain\w64devkit\bin;$env:PATH"

# GCC 的库目录（例如 ...\w64devkit\lib\gcc\x86_64-w64-mingw32\16.2.0）
$gccLib = Split-Path (gcc -print-libgcc-file-name)

# rust-mingw 自带的兼容库（随 rust-std 安装在 self-contained 目录）
$rustSelf = "$root\toolchain\rust\lib\rustlib\x86_64-pc-windows-gnu\lib\self-contained"

Copy-Item "$rustSelf\libgcc_eh.a" $gccLib -Force
Test-Path "$gccLib\libgcc_eh.a"   # True
```

`bootstrap_rust.py` 会自动完成这一步（并在报告里记录 `applied this run`）。之后
**不需要** `RUSTFLAGS` 或 `-C linker` 之类的额外参数，`rustc`/`cargo` 直接可用。
升级/重装 w64devkit 后要重跑一次 bootstrap，把补丁重新打上。

### 2.4 激活与验证

每个新开的终端执行一次：

```powershell
$root = '<仓库根目录>'
$env:PATH = "$root\toolchain\rust\bin;$root\toolchain\w64devkit\bin;$env:PATH"
```

cmd.exe 对应写法：

```bat
set PATH=<仓库根目录>\toolchain\rust\bin;<仓库根目录>\toolchain\w64devkit\bin;%PATH%
```

验证（全部应成功）：

```powershell
rustc --version
# rustc 1.100.1 (20ddd0171 2026-11-25)
cargo --version
# cargo 1.100.1 (3acc79c0c 2026-11-05)
rustc --print target-list | Select-String 'x86_64-pc-windows-gnu'

# 默认链接器就是 PATH 上的 gcc，无需 -C linker
'fn main() { println!("hello from portable rustc"); }' | Set-Content hello.rs -Encoding utf8
rustc hello.rs -o hello.exe
.\hello.exe
```

`rustc.exe` 会从自身目录加载 `rustc_driver-*.dll`，所以**不要**单独复制 `rustc.exe`，
也不要删改 `toolchain\` 目录；始终通过上面的 PATH 使用它。

## 3. 离线 cargo vendor

### 3.1 为什么必须 vendor

这台机器的 `cargo` 无法访问 crates.io（原因见第 4 节），所以依赖必须在**有网络的机器**
上预先 vendor 下来，随目录树一起带到构建机。本项目只依赖 `windows` crate（及其 14 个
传递依赖），规模可控。

### 3.2 vendor_deps.py 做了什么

分析工作区里的 `vendor_deps.py`（同样不随仓库发布）是一个可重入的 vendoring 脚本：

1. 从 crates.io **稀疏索引**解析根依赖（默认 `windows = "0.62"`）的完整正常依赖闭包
   （跳过 dev-dependencies，也不展开 target-specific 依赖）；
2. 对每个 crate 选择「最高兼容且未被 yank」的版本（模拟 cargo 的 caret/tilde/exact/
   comparison/wildcard 语义）；
3. 用 Python `urllib` 下载 `.crate`，按稀疏索引给出的 SHA-256 校验；
4. 解压到 `$root\vendor\<name>-<version>\`，写入 `.cargo-checksum.json`；
5. 生成 `vendor\vendor-manifest.json`（名称、版本、sha256、字节数、依赖原因）。

当前 `windows 0.62` 闭包共 **15 个 crate、112.48 MiB**（`windows-0.62.2` 单 crate
约 108.9 MB，是生成的 WinRT/Win32 绑定），`.crate` 文件总计约 9.7 MB：

```text
windows 0.62.2        windows-core 0.62.2      windows-collections 0.3.2
windows-future 0.3.2  windows-numerics 0.3.1   windows-implement 0.60.2
windows-interface 0.59.3  windows-link 0.2.1   windows-result 0.4.1
windows-strings 0.5.1 windows-threading 0.2.1  proc-macro2 1.0.107
quote 1.0.47          syn 2.0.119              unicode-ident 1.0.27
```

注意 `syn` 必须停在 **2.x**（`windows-implement` 要求 `^2.0`），不要被 3.x 吸引。
`windows 0.62` 这一线没有 build-dependencies、没有 target-specific 依赖，也不用
`windows-targets`/import-library 系列 crate——它用 `raw-dylib` 链接 Win32 导入。

常用命令：

```powershell
$tools = '<分析工作区>\tools'   # 本地脚本目录，不入库

python "$tools\vendor_deps.py"                # 解析 + 下载 + 解压（幂等，已存在则跳过）
python "$tools\vendor_deps.py" --only-resolve # 只打印闭包与版本，不下载
python "$tools\vendor_deps.py" --refresh-index# 重新抓稀疏索引缓存
python "$tools\vendor_deps.py" --force        # 强制重新解压全部 crate
python "$tools\vendor_deps.py" --root serde=1 # 追加一个根依赖后重新 vendor
```

幂等性：第二次运行会输出 `already vendored (skip): 15`、下载 0 字节。判断一个目录能否
跳过的依据是 `.cargo-checksum.json` 里的 `"package"` 哈希仍与索引一致；不匹配或缺失会
自动重下。**不要手工编辑 `vendor\`**，校验标记由脚本生成。

### 3.3 目录源配置与相对路径锚点

在 crate 工程里加 `.cargo/config.toml`，把 crates-io 替换成本地目录源：

```toml
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "../../vendor"
```

**关键坑：相对路径的锚点。** cargo 解析配置里的相对路径时，基准是「包含 `.cargo`
目录的父目录」，而不是 `.cargo` 目录本身：

- 配置在 `test\wintest\.cargo\config.toml` → 锚点 `test\wintest\` →
  `directory = "../../vendor"`；
- 配置在 `bs1ctl\.cargo\config.toml`（工程与 `vendor` 平级）→
  `directory = "../vendor"`；
- 配置在仓库根 `<repo>\.cargo\config.toml` → `directory = "vendor"`。

路径写错时 cargo 报的是「源不可用」，而不是配置错误，很容易误判。另一个稳妥做法是
直接写绝对路径，并在配置里显式声明离线：

```toml
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"

[net]
offline = true

[target.x86_64-pc-windows-gnu]
linker = "gcc"
ar = "ar"
```

还要注意 cargo 的配置发现是**基于当前工作目录**的：`test\wintest\.cargo\config.toml`
只在从 `test\wintest` 构建时生效；用 `--manifest-path` 从别处构建会退回仓库根配置。

### 3.4 `.cargo-checksum.json`

每个 vendored crate 根目录都必须有这个文件，否则 cargo 会把它当成损坏的源：

```json
{"files": {}, "package": "<该 .crate 的 sha256>"}
```

- `files` 留空表示不做逐文件哈希校验；
- `package` 是 Cargo.lock 记录/校验的包哈希，必须与 `.crate` 一致。

### 3.5 生成与验证

clean-room 验证（删掉 `target/` 与 `Cargo.lock`，证明版本解析完全来自目录源）：

```powershell
$root = '<仓库根目录>'
$env:PATH = "$root\toolchain\rust\bin;$root\toolchain\w64devkit\bin;$env:PATH"

Set-Location "$root\test\wintest"                       # 随便一个依赖 windows 0.62 的工程
Remove-Item -Recurse -Force target, Cargo.lock -ErrorAction SilentlyContinue
cargo build --release --offline
.\target\release\wintest.exe
```

一次实测结果（本环境）：`cargo build --release --offline` **exit 0**，干净构建约
**82.1 s**（`Finished release profile ... in 1m 22s`），cargo 从目录源
`Locking 15 packages to highest compatible versions` 后编译全部 15 个 crate；
产物 `wintest.exe` 1,776,842 字节。第二次运行 0 下载、15/15 跳过。

如果不想依赖测试工程，也可以直接构建 `bs1ctl` 自身：

```powershell
cargo build --release --offline
```

## 4. 网络限制：schannel 与 Python urllib

这台机器上 PowerShell 的 `Invoke-WebRequest`、`curl.exe`、`git`（schannel 后端）以及
`cargo` 拉取 crates.io 全部失败，报错核心一致：

```text
schannel: AcquireCredentialsHandle failed: SEC_E_NO_CREDENTIALS (0x8009030e)
```

cargo 的完整表现：

```text
error: failed to get `serde` as a dependency of package `net_probe v0.1.0`
Caused by:
  unable to update registry `crates-io`
Caused by:
  download of config.json failed
Caused by:
  [35] SSL connect error (schannel: AcquireCredentialsHandle failed:
  SEC_E_NO_CREDENTIALS (0x8009030e) - 安全程序包没有可用的凭证)
```

**教训：**

1. 这是 Windows schannel 在受限环境里拿不到凭据，不是 URL 错、不是代理问题，
   不要反复重试 `curl` / `Invoke-WebRequest` / `git clone`；
2. Python 的 `urllib`（OpenSSL 栈）在同一环境下可以正常下载，所以所有下载动作
   （Rust 组件、w64devkit、`.crate`、NuGet 包）都改走 Python；
3. 下载要**校验哈希 + 缓存 + 断点续传**，把「不可靠的网络」变成一次性成本；
4. 一旦改用本地目录源，`cargo search` / `cargo add` / `cargo publish` 会按设计失败：

   ```text
   error: crates-io is replaced with non-remote-registry source dir ...\vendor;
   include `--registry crates-io` to use crates.io
   ```

   这不影响 `cargo build` / `run` / `test`。

## 5. 常见问题

| 现象 | 原因 / 处理 |
|---|---|
| `ld.exe: cannot find -lgcc_eh` | w64devkit 缺 `libgcc_eh.a`，按 2.3 复制补丁，或重跑 `bootstrap_rust.py` |
| `rustc` 找不到 `rustc_driver-*.dll` | 只复制了 `rustc.exe`；保留完整 `toolchain\rust` 树并通过 PATH 调用 |
| `gcc not found` / 链接失败 | PATH 里没有 `toolchain\w64devkit\bin` |
| 构建时仍尝试联网 | 缺 `.cargo/config.toml`，或目录源路径锚点错误；加 `--offline` 看报错定位 |
| `no matching package named ...` | 该依赖/版本不在 `vendor\`；先在有网环境 `python "$tools\vendor_deps.py" --root 名字=需求` 再构建 |
| 相对路径 `directory = "../../vendor"` 找不到 | 锚点算错，见 3.3；可临时改为绝对路径验证 |
| `cargo add` / `cargo search` 报 crates-io 被替换 | 预期行为，见第 4 节 |
| 升级 w64devkit 后链接又失败 | 补丁丢失，重跑 `python "$tools\bootstrap_rust.py" --force` |

## 6. 从零复现清单

> 本节命令依赖分析工作区里的本地脚本（`$tools`），它们不随仓库发布；没有脚本时可照
> 第 2、3 节的手工步骤操作，效果相同。

```powershell
# 0) 进入分析工作区根目录，准备脚本目录与 PATH
$root  = (Get-Location).Path
$tools = Join-Path $root 'tools'
$env:PATH = "$root\toolchain\rust\bin;$root\toolchain\w64devkit\bin;$env:PATH"

# 1) 安装便携 Rust GNU 工具链（含 libgcc_eh.a 修复与自检）
python "$tools\bootstrap_rust.py"

# 2) 验证工具链
rustc --version; cargo --version

# 3) 准备依赖（需要能访问 crates.io 的机器/网络；Python urllib 下载）
python "$tools\vendor_deps.py"

# 4) 离线构建
cargo build --release --offline

# 5) 真机自检（可选，见 reverse-engineering.md 第 6 节）
.\target\release\bs1ctl.exe --probe
```

全部命令的退出码为 0 即视为环境就绪。工具链与 vendor 目录都是本地生成物，
不需要提交到仓库；分析脚本也不入库，参数可用 `python "$tools\<脚本名>" -h` 查看。
