# 构建 bs1ctl（轻量图形界面 + 命令行）
#
# 依赖：Rust stable（rustc >= 1.82，可通过 https://rustup.rs/ 安装）
# 用法：powershell -ExecutionPolicy Bypass -File build.ps1
$ErrorActionPreference = "Stop"

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未找到 cargo。请先安装 Rust：https://rustup.rs/"
}

# 静态链接 CRT：产物不依赖 VC++ 运行库，便于单文件分发。
# 编译期路径使用中性前缀。
$rustFlags = @(
    "-C", "target-feature=+crt-static",
    "--remap-path-prefix=$PSScriptRoot=bs1ctl"
)
if ($env:USERPROFILE) {
    $rustFlags += "--remap-path-prefix=$($env:USERPROFILE)=~"
}
$env:CARGO_ENCODED_RUSTFLAGS = $rustFlags -join [char]31
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue

Push-Location $PSScriptRoot
try {
    cargo test --release
    if ($LASTEXITCODE -ne 0) { throw "cargo test 失败（退出码 $LASTEXITCODE）" }
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }
} finally {
    Pop-Location
}

$targetDir = Join-Path $PSScriptRoot "target\release"
foreach ($name in @("bs1ctl-gui.exe", "bs1ctl.exe")) {
    $path = Join-Path $targetDir $name
    if (Test-Path $path) {
        $size = (Get-Item $path).Length
        Write-Host ("构建成功: {0}（{1:N1} KB）" -f $path, ($size / 1KB))
    } else {
        Write-Warning "缺少预期产物：$path"
    }
}

Write-Host ""
Write-Host "提示："
Write-Host "  - 图形界面：直接运行 target\release\bs1ctl-gui.exe（--tray 参数启动后只驻留托盘）"
Write-Host "  - 命令行诊断：target\release\bs1ctl.exe --help"
