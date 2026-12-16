# msvc-kit

版本选择现统一用于环境激活、查询、`doctor`、`run`、版本锁和 Ninja/CMake 文件。详见[工具链契约](docs/zh/guide/toolchain-contracts.md)，包括诊断、JSON/退出码、来源凭据与 DCC 消费者边界。发布前需使用本次源码构建的二进制。

[![Crates.io](https://img.shields.io/crates/v/msvc-kit.svg)](https://crates.io/crates/msvc-kit)
[![Crates.io Downloads](https://img.shields.io/crates/d/msvc-kit.svg)](https://crates.io/crates/msvc-kit)
[![GitHub Downloads](https://img.shields.io/github/downloads/loonghao/msvc-kit/total.svg)](https://github.com/loonghao/msvc-kit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![CI](https://github.com/loonghao/msvc-kit/actions/workflows/ci.yml/badge.svg)](https://github.com/loonghao/msvc-kit/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/loonghao/msvc-kit/graph/badge.svg)](https://codecov.io/gh/loonghao/msvc-kit)
[![docs.rs](https://img.shields.io/docsrs/msvc-kit)](https://docs.rs/msvc-kit)

[English](README.md) | 中文

---

面向 Rust/Windows 的便携式 MSVC 构建工具安装器与管理器。

## 三步上手

```bash
# 安装 CLI
cargo install msvc-kit

# 下载最新 MSVC + Windows SDK 到默认数据目录
msvc-kit download

# 应用环境到当前 shell (PowerShell)
msvc-kit setup --script --shell powershell | Invoke-Expression
```

## 功能特性

- **下载 MSVC 编译器** - 从微软服务器下载
- **下载 Windows SDK** - 到指定目录
- **自动配置环境** - 兼容 `cc-rs`
- **多版本多架构管理** - 支持 x64、x86、arm64、arm
- **提供库 API** - 可编程使用
- **断点续传** - 基于 redb 索引快速跳过
- **清单缓存** - 支持 ETag/Last-Modified 条件请求
- **TLS 后端** - 使用 `native-tls`（Windows schannel），避免 `rustls`/`awslc-sys` 构建问题
- **多格式解压** - 支持 VSIX、MSI、CAB
- **Visual Studio channel 选择** - 自动选择最新已发布的 channel（VS 2026 / VS 2022），也可用 `--vs-channel` 固定
- **哈希校验** - SHA256 验证
- **安装计划与干跑** - `msvc-kit plan` 可输出稳定、机器可读的计划文档（`--format json`）；`msvc-kit apply --check-only` 可只复核不安装
- **事务安装与恢复** - 分阶段解压、预写日志、回滚，中断后下次安装自动恢复
- **内容寻址缓存与维护** - `msvc-kit cache import|verify|gc`、清单驱动的 `clean`，以及针对安装树的 `verify`/`repair`
- **构建 profile 与裁剪** - 依赖解析构建 profile 与仅作用于 staging 的裁剪（`full`、`portable`、`minimal`、`custom`）
- **自动更新** - 基于 [axoupdater](https://github.com/axodotdev/axoupdater)，兼容 cargo-dist 发布流程

## 安装

- **通过 Winget（推荐）**
  ```powershell
  winget install loonghao.msvc-kit
  ```
- **通过 PowerShell 脚本**
  ```powershell
  irm https://github.com/loonghao/msvc-kit/releases/latest/download/install.ps1 | iex
  ```
- **从 crates.io**
  ```bash
  cargo install msvc-kit
  ```
- **预编译二进制文件**
  ```powershell
  # 下载并解压到 PATH 中的目录
  Invoke-WebRequest -Uri "https://github.com/loonghao/msvc-kit/releases/latest/download/msvc-kit-x86_64-pc-windows-msvc.zip" -OutFile msvc-kit.zip
  Expand-Archive msvc-kit.zip -DestinationPath $env:USERPROFILE\.cargo\bin -Force
  ```
- **从源码**
  ```bash
  git clone https://github.com/loonghao/msvc-kit.git
  cd msvc-kit
  cargo install --path .
  ```

## 开发（vx）

本项目使用 `vx` 管理工具链，所有命令统一通过 `justfile` 运行。

```bash
# 安装 vx.toml 中声明的工具
vx setup

# 查看所有可用命令
vx just --list

# 本地执行完整 CI 流程
vx just ci
```

## 发布的 Bundle

- 每次打 tag（或 release-please 生成的发布）时，CI 会为 `x64`、`x86`、`arm64` 架构构建并上传 `msvc-bundle-<msvc>-<sdk>-<arch>.zip` 到对应的 GitHub Release。
- Bundle 由 `msvc-kit bundle --accept-license` 创建，下载即表示你接受 [Microsoft Visual Studio License Terms](https://visualstudio.microsoft.com/license-terms/)。

## 快速开始 (CLI)

### 下载

```bash
# 下载最新版本
msvc-kit download

# 指定版本/目录/架构
# MSVC 版本可以是短格式 (14.44) 或完整格式 (14.44.34823)
msvc-kit download \
  --msvc-version 14.44 \
  --sdk-version 10.0.26100.0 \
  --target C:\msvc-kit \
  --arch x64

# 仅下载 MSVC（跳过 SDK）
msvc-kit download --no-sdk

# 仅下载 SDK（跳过 MSVC）
msvc-kit download --no-msvc

# 控制并行下载数（默认 4）
msvc-kit download --parallel-downloads 8

# 跳过哈希校验
msvc-kit download --no-verify

# 固定 Visual Studio channel（默认：最新已发布的 channel）
msvc-kit download --vs-channel 2022

# 追加可选 MSVC 组件（可重复）
msvc-kit download --include-component spectre --include-component mfc

# 按包名排除（大小写不敏感子串匹配，可重复）
msvc-kit download --exclude-pattern arm64
```

主机架构会自动检测。只有 `msvc-kit bundle` 提供显式 `--host-arch`，
`msvc-kit download` 直接使用当前机器的架构。`--include-component` 接受
`spectre`、`mfc`、`atl`、`asan`、`uwp`、`cli`、`modules`、`redist`
和 `custom:<pattern>`。

> **注意：** MSVC 版本可以使用短格式（如 `14.44`），会自动解析到最新构建版本；也可以使用完整格式（如 `14.44.34823`）指定特定构建。

#### 安装计划与执行

`plan` 只解析版本与包，不下载 payload、不写目标目录。默认输出带 `plan_id` 的可读摘要；`--format json` 输出规范计划文档，
`--output FILE` 把计划 JSON 写入文件。
`--no-cache` 会用全新临时目录拉取 manifest，既不读也不写持久 manifest 缓存。

```bash
msvc-kit plan --msvc-version 14.44 --sdk-version 10.0.26100.0 --arch x64
msvc-kit plan --format json --output install-plan.json
msvc-kit plan --profile cpp-spectre --no-cache

# 只复核已保存的计划，不安装、不下载 payload
msvc-kit apply install-plan.json --check-only

# 按计划里固定的版本/URL/SHA256 执行，不再重新解析 "latest"
msvc-kit apply install-plan.json
```

`apply` 会校验计划 schema 与内容身份，拒绝有阻塞冲突的计划，并复核 manifest
摘要、待复用缓存 payload 的哈希以及剩余空间；不匹配即判为 stale，需重跑 `plan`。
`apply --prune-profile` 选择仅作用于 staging 的裁剪 profile（默认 `full`）。

`--profile` 支持 `c-native`、`cpp-native`、`cpp-desktop`、`cpp-mfc`、
`cpp-spectre` 和 `cross-arm64`。`cross-arm64` 固定目标架构为 `arm64`，
`cpp-spectre` 会追加 Spectre 组件。`--include-component` 与
`--exclude-pattern` 在 `plan` / `download` 上仍可作为覆盖项。

完整命令参考、缓存命令、裁剪 profile 与库 API 见
[Plan、Apply 与缓存（英文）](docs/guide/cli-plan-apply-cache.md)。

#### Windows SDK 解压说明

Windows SDK payload 中既有 MSI，也有放在同一目录下的 CAB source media。解压过程中请保持下载缓存完整；如果单独删除 CAB，Windows Installer 可能会因为找不到源介质而返回 `1619`。

部分可选 SDK MSI（例如 Application Verifier、WinRT Intellisense）并不是 MSVC/Rust 编译工具链必需组件，并且在较长路径或受限环境下可能因为行政解压返回 `1603`。msvc-kit 会跳过这些可选 MSI，继续解压编译所需的 SDK headers、libraries、tools 和 redistributables。

如果 SDK 解压仍失败：

- 优先使用较短的目标目录，例如 `msvc-kit download --target C:\msvc-kit`。
- 如果错误提示缺少 source media，清理 SDK 缓存后重试：`msvc-kit clean --all --cache`。
- 如果错误码是 `1618`，等待 Windows Update 或其他安装程序完成后再运行。
- 报告问题时设置 `RUST_LOG=debug`，这样日志里会包含失败的 MSI、目标目录和 SDK 解压计划。

开发者指引：

- 将 SDK CAB 视为 MSI 的 source media，而不是要单独解包的归档文件。
- 除非某个可选 SDK MSI 被真实编译流程证明必需，否则保持可跳过/可排除。
- 调用 `msiexec` 时尽量使用短路径或规范化路径，并为已知问题包名保留回归测试，避免 manifest 更新后再次引入同类问题。

**版本兼容性速查：**

| 场景 | MSVC | SDK | 命令 |
|------|------|-----|------|
| 最新版（推荐） | `14.44` | `10.0.26100.0` | `msvc-kit download` |
| Windows 11 开发 | `14.42`+ | `10.0.22621.0`+ | `msvc-kit download --sdk-version 10.0.22621.0` |
| 最大 Win10 兼容性 | `14.40` | `10.0.19041.0` | `msvc-kit download --msvc-version 14.40 --sdk-version 10.0.19041.0` |

详见 [版本兼容性指南](docs/guide/cli-download.md#version-compatibility-guide)。

### 配置环境

```bash
# 为当前 shell 生成脚本
msvc-kit setup --script --shell powershell | Invoke-Expression

# 或者 CMD
msvc-kit setup --script --shell cmd > setup.bat && setup.bat

# 生成可移植脚本（安装根锚定在相对脚本自身所在目录的位置）
msvc-kit setup --script --shell cmd --portable-root "%~dp0runtime" > setup.bat

# 或锚定到固定目录
msvc-kit setup --script --shell cmd --portable-root "D:\build\runtime" > setup.bat

# 或者 Bash/WSL
eval "$(msvc-kit setup --script --shell bash)"

# 持久化到 Windows 注册表（需要管理员权限）
msvc-kit setup --persistent
```

### 创建可移植 Bundle

创建包含 MSVC 工具链的独立 bundle，可在任何地方使用：

```bash
# 创建 bundle（需要接受微软许可证）
msvc-kit bundle --accept-license

# 指定输出目录和架构
msvc-kit bundle --accept-license --output ./my-msvc-bundle --arch x64

# 交叉编译 bundle（x64 主机编译 ARM64 目标）
msvc-kit bundle --accept-license --host-arch x64 --arch arm64

# 同时创建 zip 压缩包
msvc-kit bundle --accept-license --zip

# 指定版本
msvc-kit bundle --accept-license --msvc-version 14.44 --sdk-version 10.0.26100.0
```

Bundle 包含：
- `msvc-kit.exe` - CLI 工具
- `VC/Tools/MSVC/{version}/` - MSVC 编译器和工具
- `Windows Kits/10/` - Windows SDK
- `setup.bat` - CMD 激活脚本
- `setup.ps1` - PowerShell 激活脚本
- `setup.sh` - Bash/WSL 激活脚本
- `README.txt` - 使用说明

使用方法：
```bash
# 解压并运行 setup 脚本
cd msvc-bundle
setup.bat          # CMD
.\setup.ps1        # PowerShell
source setup.sh    # Bash/WSL

# 现在 cl, link, nmake 可用了
cl /nologo test.c
```

### 查看版本

```bash
msvc-kit list              # 显示已安装版本
msvc-kit list --available  # 显示微软可用版本
```

### 清理

```bash
msvc-kit clean --msvc-version 14.44   # 删除指定 MSVC 版本
msvc-kit clean --sdk-version 10.0.26100.0  # 删除指定 SDK 版本
msvc-kit clean --all                  # 删除所有已安装版本
msvc-kit clean --all --cache          # 同时清理下载缓存
```

`clean` 由安装清单驱动：只删除清单中登记且字节哈希仍与安装时一致的文件；
被修改过或未登记的文件会保留并报告。`--cache` 是单独、显式的下载缓存清理。

### 校验与修复

```bash
msvc-kit verify                       # 按安装清单校验已安装文件
msvc-kit verify --format json         # 机器可读的差异输出
msvc-kit repair                       # 从缓存重放载荷修复损坏/缺失文件
```

`verify` 在该选择所属目录树内报告 `missing`、`modified` 与 `extra` 文件，
发现差异时返回非零退出码。`repair` 要求清单记录的源载荷仍在本地
`downloads/` 缓存中；载荷缺失或哈希不符时直接拒绝修复。

#### 内容寻址缓存

```bash
msvc-kit cache import path/to/payload.vsix   # 按 SHA-256 导入 blob（可重复运行）
msvc-kit cache verify                        # 重哈希所有 blob，损坏的隔离
msvc-kit cache verify <digest>               # 校验单个 digest
msvc-kit cache gc                            # 仅报告可清理 blob（dry-run）
msvc-kit cache gc --apply                    # 真正删除未引用的 blob
```

`cache gc` 默认只报告，删除必须显式加 `--apply`。blob store 位于所配置的
manifest 缓存目录旁边。pins 文件损坏时 GC 拒绝清理，保留较新的 blob，
且不会跟随符号链接/junction 跑出缓存根目录。

### 配置

配置文件位置（Windows）：`%APPDATA%\loonghao\msvc-kit\config\config.toml`

```bash
msvc-kit config                        # 显示当前配置
msvc-kit config --set-dir C:\msvc-kit  # 设置安装目录
msvc-kit config --set-msvc 14.44       # 设置默认 MSVC 版本
msvc-kit config --set-sdk 10.0.26100.0 # 设置默认 SDK 版本
msvc-kit config --set-vs-channel 2022  # 设置默认 Visual Studio channel
msvc-kit config --reset                # 重置为默认值
```

`msvc-kit config` 会打印解析到的配置文件路径和正在使用的缓存目录。
平台默认路径见[默认路径](#默认路径)。

便携模式把 `config.toml` 放在可执行文件旁，`--config` 可让单次运行使用任意文件或目录：

```bash
msvc-kit config --portable                    # config.toml 与 msvc-kit.exe 同目录
msvc-kit config --no-portable                 # 回到每用户配置目录
msvc-kit --config D:\portable\my.toml config  # 使用指定文件
```

### 打印环境变量

```bash
msvc-kit env                  # 输出为 shell 脚本
msvc-kit env --format json    # 输出为 JSON
```

### 默认路径

| 路径 | Windows | Linux | macOS |
|------|---------|-------|-------|
| 安装根目录 | `%LOCALAPPDATA%\loonghao\msvc-kit\data` | `$XDG_DATA_HOME/msvc-kit`（默认 `~/.local/share/msvc-kit`） | `~/Library/Application Support/com.loonghao.msvc-kit` |
| 配置文件 | `%APPDATA%\loonghao\msvc-kit\config\config.toml` | `$XDG_CONFIG_HOME/msvc-kit/config.toml`（默认 `~/.config/msvc-kit/config.toml`） | `~/Library/Application Support/com.loonghao.msvc-kit/config.toml` |
| 缓存根目录 | `%LOCALAPPDATA%\loonghao\msvc-kit\cache` | `$XDG_CACHE_HOME/msvc-kit`（默认 `~/.cache/msvc-kit`） | `~/Library/Caches/com.loonghao.msvc-kit` |

缓存根目录下保存清单缓存（`<cache root>/manifests/`，即 `<缓存根目录>/manifests/`）。
它会跟随安装根目录：`MSVC_KIT_DIR`、`config --set-dir` 以及 TOML 中显式的
`cache_dir` 都会让它一起移动。

### 环境变量

| 变量 | 作用范围 | 说明 |
|------|----------|------|
| `MSVC_KIT_DIR` | CLI + 库 | 覆盖安装目录 |
| `MSVC_KIT_CONFIG` | CLI + 库 | 指定配置文件或目录 |
| `MSVC_KIT_PORTABLE` | CLI + 库 | `1`、`true`、`yes` 或 `on` 时只对单次运行启用便携模式 |
| `MSVC_KIT_VS_CHANNEL` | CLI + 库 | 固定 Visual Studio channel（`17`、`2022`、`auto` 等） |
| `MSVC_KIT_INNER_PROGRESS` | CLI + 库 | 显示详细解压进度 |
| `MSVC_KIT_INSTALL_DIR`、`MSVC_KIT_MSVC_VERSION`、`MSVC_KIT_SDK_VERSION`、`MSVC_KIT_PARALLEL_DOWNLOADS`、`MSVC_KIT_VERIFY_HASHES`、`MSVC_KIT_DRY_RUN`、`MSVC_KIT_INCLUDE_COMPONENTS`、`MSVC_KIT_EXCLUDE_PATTERNS` | 仅库 | 由 `DownloadOptions::default()` 读取；CLI 的选项来自命令行参数和配置文件 |

两个全局 flag 对所有子命令生效：`--config <PATH>` 让单次运行使用其他配置文件或目录，
`--verbose` 把日志级别提升到 `debug`。

### 自动更新

```bash
# 仅检查更新，不安装
msvc-kit update --check

# 更新到最新版本
msvc-kit update

# 更新到指定版本
msvc-kit update --version 0.2.5
```

自动更新功能由 [axoupdater](https://github.com/axodotdev/axoupdater) 驱动，直接查询 GitHub Releases。兼容 cargo-dist 和自定义发布流程。安装更新时，msvc-kit 会锁定当前安装根目录，并在报告成功前验证更新后的可执行文件是否返回预期版本。`self-update` 特性默认启用，构建时可通过 `--no-default-features` 禁用。

### 把 MSVC 安装到 Visual Studio（供 UBT 发现）

Unreal Build Tool（UBT）通过扫描 Visual Studio 的安装目录来发现 MSVC 工具链。
如果 msvc-kit 把工具链下载到自定义位置（例如 `C:\msvc-kit\14.36`），UBT 找不到它。
`install-into-vs` 子命令会把工具链文件复制进 VS 的工具链目录，使其对 UBT 可见。

```bash
# 查看 VS 实例及其已注册的 MSVC 版本
msvc-kit install-into-vs --check

# 把指定的已下载工具链安装进 VS
msvc-kit install-into-vs --dir C:\msvc-kit\14.36

# 自动检测并安装最新下载的工具链
msvc-kit install-into-vs --auto
```

> ⚠️  该命令通常**需要管理员权限**，因为它要写入
> `C:\Program Files (x86)\Microsoft Visual Studio\...`。

**UE 5.2 + MSVC 14.36 CI 集成示例：**

在 GitHub Actions 自托管 runner 上构建 Unreal Engine 插件时，msvc-kit 可以准备引擎要求的确切 MSVC 版本：

```yaml
- name: Ensure MSVC 14.36 toolchain
  shell: pwsh
  run: |
    $msvcKitExe = "C:\msvc-kit\bin\msvc-kit.exe"
    $msvcTargetDir = "C:\msvc-kit\14.36"

    # 若未缓存则下载
    if (-not (Test-Path "$msvcTargetDir\VC\Tools\MSVC")) {
      & $msvcKitExe download --msvc-version 14.36 --no-sdk --dir $msvcTargetDir --arch x64
    }

    # 为本次 job 激活工具链
    $envScript = & $msvcKitExe setup --script --shell powershell --dir $msvcTargetDir
    if ($LASTEXITCODE -ne 0) { throw "msvc-kit setup failed" }
    Invoke-Expression ($envScript -join "`n")

    # 安装进 VS 供 UBT 发现（需要管理员权限）
    & $msvcKitExe install-into-vs --dir $msvcTargetDir
```

## 缓存机制

| 缓存类型 | 位置 | 说明 |
|----------|------|------|
| 下载索引 | `<安装目录>/downloads/{msvc\|sdk}/.../index.db` | redb 数据库，跟踪下载状态 |
| 清单缓存 | `<缓存根目录>/manifests/` | VS 清单缓存，支持 ETag/Last-Modified；随 `MSVC_KIT_DIR` 与 `config --set-dir` 移动 |
| 解压标记 | `<安装目录>/.msvc-kit-extracted/` | 跳过已解压的包 |

- **进度显示**：默认单行转圈。设置 `MSVC_KIT_INNER_PROGRESS=1` 显示详细文件进度。
- **跳过逻辑**：以下情况会跳过下载：
  - `cached`：索引中存在且哈希匹配
  - `304`：服务器返回未修改（ETag/Last-Modified 匹配）
  - `size match`：文件大小匹配（尽力而为，代码中有注释说明）

## TLS 后端配置

默认情况下，msvc-kit 使用 `native-tls`（Windows 上为 SChannel），以避免编译时需要安装 `cmake` 和 `NASM`。这解决了 [aws-lc-sys 构建问题](https://github.com/loonghao/msvc-kit/issues/44)。

| Feature | TLS 后端 | 构建依赖 | 默认 |
|---------|----------|------------|------|
| `native-tls` | 平台原生（SChannel/OpenSSL） | 无 | ✓ |
| `rustls-tls` | rustls + aws-lc-rs | cmake, NASM | - |

```toml
# 默认: native-tls（推荐，无额外构建依赖）
[dependencies]
msvc-kit = "0.2"

# 或显式选择 TLS 后端:
msvc-kit = { version = "0.2", default-features = false, features = ["native-tls"] }

# 使用 rustls（Windows 上需要 cmake + NASM）:
msvc-kit = { version = "0.2", default-features = false, features = ["rustls-tls"] }
```

## 库用法

```toml
[dependencies]
msvc-kit = "0.2"
```

```rust
use msvc_kit::{download_msvc, download_sdk, setup_environment, DownloadOptions};
use msvc_kit::{list_available_versions, Architecture};

#[tokio::main]
async fn main() -> msvc_kit::Result<()> {
    // 列出微软可用版本
    let versions = list_available_versions().await?;
    println!("最新 MSVC: {:?}", versions.latest_msvc);
    println!("最新 SDK: {:?}", versions.latest_sdk);

    // 使用 Builder 模式下载
    let options = DownloadOptions::builder()
        .target_dir("C:/msvc-kit")
        .arch(Architecture::X64)
        .build();

    let msvc = download_msvc(&options).await?;
    let sdk = download_sdk(&options).await?;
    let env = setup_environment(&msvc, Some(&sdk))?;

    println!("cl.exe: {:?}", env.cl_exe_path());
    Ok(())
}
```

详见 [库 API 文档](docs/api/library.md)。

## 架构支持

| 架构 | 主机 | 目标 | 说明 |
|------|------|------|------|
| `x64` | ✓ | ✓ | 64 位 x86 |
| `x86` | ✓ | ✓ | 32 位 x86 |
| `arm64` | ✓ | ✓ | ARM64 |
| `arm` | - | ✓ | ARM 32 位（仅目标） |

## 许可证

MIT 许可证 - 参见 `LICENSE`。

**重要：微软软件许可声明**

本工具下载的 MSVC 编译器和 Windows SDK 是微软的财产，
受 [Microsoft Visual Studio 许可条款](https://visualstudio.microsoft.com/license-terms/) 约束。

- **msvc-kit** 本身采用 MIT 许可证
- MSVC Build Tools 和 Windows SDK **不可再分发** - 用户必须直接下载
- 使用 `msvc-kit download` 或 `msvc-kit bundle --accept-license` 即表示您同意微软的许可条款
- 本工具仅自动化下载过程，不分发微软软件
