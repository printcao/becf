# 从源码构建 becf

本仓库只提供 becf 引擎本体。按本文操作，克隆后即可在本机编译并启动编辑器。

## 1. 支持平台

- **Windows 10 / 11 x64**。编辑器的窗口、GL 上下文与 GPU 直显走 Win32 平台层；Linux/macOS 当前不提供可用的窗口后端。
- **Rust**：仓库内 `rust-toolchain.toml` 固定 `1.88.0`，`Cargo.toml` 声明 `rust-version = "1.88"`。使用 `rustup` 时无需手动选版本，进入目录会自动切换。
- **C++ 链接器**：Rust 的 MSVC 目标需要 `link.exe`，由 Visual Studio Build Tools 提供。
- **Git**。

## 2. 一次性准备编译链

### 2.1 安装 Rust

打开 PowerShell：

```powershell
winget install --id Rustlang.Rustup -e
```

安装后重开终端，确认：

```powershell
rustup --version
cargo --version
```

### 2.2 安装 Visual Studio Build Tools

只装编译所需的 C++ 工具链即可：

```powershell
winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

如果机器上已有 Visual Studio 2022，请在安装器里确认勾选：

- **使用 C++ 的桌面开发**（Desktop development with C++）
- Windows 10 或 Windows 11 SDK
- MSVC v143 x64/x86 生成工具

验证链接器：

```powershell
where.exe link.exe
```

能输出路径即可。若没有，请从开始菜单打开 **x64 Native Tools Command Prompt for VS 2022**，在该窗口里执行后面的构建命令。

## 3. 构建并启动

### 3.1 一键检查 + 构建

在仓库根目录执行：

```powershell
powershell -ExecutionPolicy Bypass -File tools\bootstrap.ps1
```

脚本会检查 Rust、`link.exe` 和平台，然后编译 `becf`、`mainstream`、`Secondaryflow` 三个产物。成功后启动：

```powershell
cargo run -p becf
```

### 3.2 手动构建

```powershell
cargo build -p becf -p mainstream -p secondaryflow
cargo run -p becf
```

首次构建需要下载 crates.io 依赖并编译，耗时取决于机器；之后为增量构建。

### 3.3 发布版目录

需要可独立运行的 `dist\` 时：

```powershell
powershell -ExecutionPolicy Bypass -File tools\build.ps1
powershell -ExecutionPolicy Bypass -File tools\run.ps1
```

`tools\build.ps1` 会执行 release 构建，并把 `becf.exe`、`mainstream.dll`、`Secondaryflow.dll` 复制到 `dist\`。

## 4. 常见问题

**`link.exe not found` 或 `LNK1104`**

没有安装 MSVC 链接器，或当前终端没有 VS 环境。安装第 2.2 节的 C++ 工作负载，或改用 “x64 Native Tools Command Prompt for VS 2022”。

**`failed to select a version for libc`**

`Cargo.lock` 与本地缓存不一致。执行：

```powershell
cargo update -p libc
```

然后重新构建。

**启动后没有画面 / GPU 初始化失败**

默认后端是 `gl`。可显式指定并观察回退原因：

```powershell
$env:BECF_RENDER_BACKEND = "gl"
cargo run -p becf
```

`rust` 为 CPU 诊断后端，`vk` 为实验后端。无 GPU 环境可用 `rust` 验证逻辑，但 3D 性能与画面不代表正式效果。

**第一次构建很慢**

首次需要拉取全部依赖并编译；后续只编译改动 crate。构建缓存位于 `target\`，不要提交。

## 5. 目录说明

| 路径 | 内容 |
|---|---|
| `crates/becf-core` | 数学、帧缓冲、软光栅、资源与场景基础类型 |
| `crates/becf-gpu` | GPU 固定管线光栅、GL/VK 后端 |
| `crates/becf-platform` | 引擎自带的 Win32 窗口/DC 平台层，无外部私有依赖 |
| `crates/becf-engine` | 编辑器、运行时、组件、场景、脚本宿主 |
| `crates/becf-assets` | OBJ/MTL/GLB 导入与资产处理 |
| `crates/becf-script` | BECF / Lua / Python 脚本 VM 接入 |
| `crates/mainstream` | 主运行时 DLL |
| `crates/secondaryflow` | 次级运行时 DLL |
| `crates/secondaryflow/libs/libs.bin` | 公开构建的空内嵌库容器；游戏专用库不进入引擎 |
| `crates/launcher` | `becf.exe` 启动器 |
| `manual/` | 引擎教程 |
| `tools/` | 通用构建、运行、打包与诊断脚本 |

仓库的公开边界与提交规则见 [MAINTAINING.md](MAINTAINING.md)。
