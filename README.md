# msvc-kit

[![Crates.io](https://img.shields.io/crates/v/msvc-kit.svg)](https://crates.io/crates/msvc-kit)
[![Crates.io Downloads](https://img.shields.io/crates/d/msvc-kit.svg)](https://crates.io/crates/msvc-kit)
[![GitHub Downloads](https://img.shields.io/github/downloads/loonghao/msvc-kit/total.svg)](https://github.com/loonghao/msvc-kit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![CI](https://github.com/loonghao/msvc-kit/actions/workflows/ci.yml/badge.svg)](https://github.com/loonghao/msvc-kit/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/loonghao/msvc-kit/graph/badge.svg)](https://codecov.io/gh/loonghao/msvc-kit)
[![docs.rs](https://img.shields.io/docsrs/msvc-kit)](https://docs.rs/msvc-kit)

[English](README.md) | [中文](README_zh.md)

---

A portable MSVC Build Tools installer and manager for Rust/Windows.

Selected versions now flow consistently through activation, queries, `doctor`, `run`, locks and Ninja/CMake files. See [toolchain contracts](docs/guide/toolchain-contracts.md) for diagnostics, JSON/exit behavior, acquisition receipts and DCC consumer boundaries. These additions require a binary built from this revision until included in a release.

### TL;DR

```bash
# Install the CLI
cargo install msvc-kit

# Download latest MSVC + Windows SDK into default data dir
msvc-kit download

# Apply environment to current shell (PowerShell)
msvc-kit setup --script --shell powershell | Invoke-Expression
```

### Features

- **Download MSVC compiler** from Microsoft servers
- **Download Windows SDK** to a chosen directory
- **Auto environment setup** for immediate use (cc-rs compatible)
- **Version management** for host/target architectures (x64, x86, arm64, arm)
- **Library API** for programmatic usage
- **Atomic downloads** with a redb index and verified cache reuse
- **Manifest caching** with ETag/Last-Modified conditional requests
- **TLS backend** uses `native-tls` (Windows schannel) to avoid `rustls`/`awslc-sys` build issues
- **Multi-format extraction** (VSIX, MSI, CAB)
- **Visual Studio channel selection** - auto-selects the newest published channel (VS 2026 / VS 2022), pinnable via `--vs-channel`
- **Hash verification** with SHA256
- **Install plans and dry runs** - `msvc-kit plan` emits a stable, machine-readable plan document (`--format json`); `msvc-kit apply --check-only` can revalidate it without installing
- **Transactional install and recovery** - staged extraction, write-ahead journal, rollback, and automatic recovery on the next install after an interrupted run
- **Content-addressed cache and maintenance** - `msvc-kit cache import|verify|gc`, manifest-driven `clean`, and `verify`/`repair` for installed trees
- **Build profiles and pruning** - dependency-resolved build profiles plus staging-only pruning (`full`, `portable`, `minimal`, `custom`)
- **Self-update** via [axoupdater](https://github.com/axodotdev/axoupdater), compatible with cargo-dist releases

### Installation

- **Via Winget (Recommended)**
  ```powershell
  winget install loonghao.msvc-kit
  ```
- **Via PowerShell Script**
  ```powershell
  irm https://github.com/loonghao/msvc-kit/releases/latest/download/install.ps1 | iex
  ```
- **From crates.io**
  ```bash
  cargo install msvc-kit
  ```
- **Pre-built Binaries**
  ```powershell
  # Download and extract to a directory in your PATH
  Invoke-WebRequest -Uri "https://github.com/loonghao/msvc-kit/releases/latest/download/msvc-kit-x86_64-pc-windows-msvc.zip" -OutFile msvc-kit.zip
  Expand-Archive msvc-kit.zip -DestinationPath $env:USERPROFILE\.cargo\bin -Force
  ```
- **From source**
  ```bash
  git clone https://github.com/loonghao/msvc-kit.git
  cd msvc-kit
  cargo install --path .
  ```

### Development (vx)

This project uses `vx` to manage toolchains and runs all commands through the `justfile`.

```bash
# Install tools defined in vx.toml
vx setup

# List available commands
vx just --list

# Run the full CI pipeline locally
vx just ci
```

### Release bundles

- On every tagged release (or release-please cut), CI builds and uploads `msvc-bundle-<msvc>-<sdk>-<arch>.zip` for `x64`, `x86`, and `arm64` directly to the GitHub Release.
- Bundles are created via `msvc-kit bundle --accept-license`; by downloading you agree to the Microsoft Visual Studio License Terms.

### Quick Start (CLI)

#### Download

```bash
# Latest versions
msvc-kit download

# Specify versions / dirs / arch
# MSVC version can be short (14.44) or full (14.44.34823)
msvc-kit download \
  --msvc-version 14.44 \
  --sdk-version 10.0.26100.0 \
  --target C:\msvc-kit \
  --arch x64

# Download only MSVC (skip SDK)
msvc-kit download --no-sdk

# Download only SDK (skip MSVC)
msvc-kit download --no-msvc

# Control parallel downloads (default: 4)
msvc-kit download --parallel-downloads 8

# Skip hash verification
msvc-kit download --no-verify

# Pin the Visual Studio channel (default: newest published channel)
msvc-kit download --vs-channel 2022

# Add optional MSVC components (repeatable)
msvc-kit download --include-component spectre --include-component mfc

# Exclude packages by case-insensitive substring match (repeatable)
msvc-kit download --exclude-pattern arm64
```

The host architecture is detected automatically. Only `msvc-kit bundle` takes an
explicit `--host-arch`; `msvc-kit download` derives it from the running machine.
`--include-component` accepts `spectre`, `mfc`, `atl`, `asan`, `uwp`, `cli`,
`modules`, `redist` and `custom:<pattern>`.

> **Note:** MSVC version can be specified as short format (e.g., `14.44`) which auto-resolves to the latest build, or full format (e.g., `14.44.34823`) for a specific build.

#### Plan and Apply

`plan` resolves versions and packages without downloading payloads or writing to
the target tree. It prints a human-readable summary with `plan_id` by default; `--format json`
prints the canonical plan document, and `--output FILE` writes the plan JSON
to a file. `--no-cache` fetches manifests into a fresh temporary directory and
never reads or writes the persistent manifest cache.

```bash
msvc-kit plan --msvc-version 14.44 --sdk-version 10.0.26100.0 --arch x64
msvc-kit plan --format json --output install-plan.json
msvc-kit plan --profile cpp-spectre --no-cache

# Revalidate a saved plan; no install, no payload download
msvc-kit apply install-plan.json --check-only

# Execute the pinned plan (no re-resolution of "latest")
msvc-kit apply install-plan.json
```

`apply` verifies the plan schema and content identity, refuses plans with
blocking conflicts, and checks that the manifest digest, reused cached payload
hashes, and free space still match. A mismatch is reported as a stale plan;
rerun `plan` to resolve against the current source state. `apply --prune-profile`
selects a staging-only pruning profile (`full` by default).

`--profile` accepts `c-native`, `cpp-native`, `cpp-desktop`, `cpp-mfc`,
`cpp-spectre` and `cross-arm64`. `cross-arm64` pins the target architecture to
`arm64`; `cpp-spectre` adds the Spectre component. `--include-component` and
`--exclude-pattern` remain valid overrides on `plan` and `download`.

See [Plan, Apply & Cache](docs/guide/cli-plan-apply-cache.md) for the full
command reference, cache commands, pruning profiles, and library APIs.

#### Windows SDK extraction notes

Windows SDK payloads contain MSI installers plus adjacent CAB source media. Keep the download cache intact while extraction runs; deleting individual CAB files can make Windows Installer fail with `1619`.

Some optional SDK MSI packages, such as Application Verifier and WinRT Intellisense, are not required for MSVC/Rust toolchains and may fail administrative extraction with `1603` on long or constrained paths. msvc-kit skips those optional MSI packages and keeps extracting the SDK headers, libraries, tools, and redistributables needed for compilation.

If SDK extraction still fails:

- Prefer a short target directory, for example `msvc-kit download --target C:\msvc-kit`.
- Clear the SDK cache and retry if the error mentions missing source media: `msvc-kit clean --all --cache`.
- Wait for Windows Update or another installer if the error is `1618`.
- Set `RUST_LOG=debug` when reporting an issue so the failing MSI, target directory, and extraction plan are visible.

Developer guidance:

- Treat SDK CAB files as MSI source media, not standalone archives to unpack.
- Keep non-essential SDK MSI packages opt-out/skippable unless they are needed by a verified compiler workflow.
- Use short or normalized paths for `msiexec` whenever possible, and keep tests for known-problem package names so manifest changes do not reintroduce the regression.

**Version Compatibility Quick Reference:**

| Scenario | MSVC | SDK | Command |
|----------|------|-----|---------|
| Latest (recommended) | `14.44` | `10.0.26100.0` | `msvc-kit download` |
| Windows 11 development | `14.42`+ | `10.0.22621.0`+ | `msvc-kit download --sdk-version 10.0.22621.0` |
| Maximum Win10 compat | `14.40` | `10.0.19041.0` | `msvc-kit download --msvc-version 14.40 --sdk-version 10.0.19041.0` |

See [Version Compatibility Guide](docs/guide/cli-download.md#version-compatibility-guide) for detailed information.

#### Setup Environment

```bash
# Generate script for current shell
msvc-kit setup --script --shell powershell | Invoke-Expression

# Or for CMD
msvc-kit setup --script --shell cmd > setup.bat && setup.bat

# Portable script (install root anchored at a path relative to the script's own directory)
msvc-kit setup --script --shell cmd --portable-root "%~dp0runtime" > setup.bat

# Or anchor it at a fixed directory
msvc-kit setup --script --shell cmd --portable-root "D:\build\runtime" > setup.bat

# Or for Bash/WSL
eval "$(msvc-kit setup --script --shell bash)"

# Persist to Windows registry (requires admin)
msvc-kit setup --persistent
```

#### Create Portable Bundle

Create a self-contained bundle with MSVC toolchain that can be used anywhere:

```bash
# Create bundle (requires accepting Microsoft license)
msvc-kit bundle --accept-license

# Specify output directory and architecture
msvc-kit bundle --accept-license --output ./my-msvc-bundle --arch x64

# Cross-compilation bundle (x64 host targeting ARM64)
msvc-kit bundle --accept-license --host-arch x64 --arch arm64

# Also create a zip archive
msvc-kit bundle --accept-license --zip

# Specify versions
msvc-kit bundle --accept-license --msvc-version 14.44 --sdk-version 10.0.26100.0
```

The bundle contains:
- `msvc-kit.exe` - CLI tool
- `VC/Tools/MSVC/{version}/` - MSVC compiler and tools
- `Windows Kits/10/` - Windows SDK
- `setup.bat` - CMD activation script
- `setup.ps1` - PowerShell activation script
- `setup.sh` - Bash/WSL activation script
- `README.txt` - Usage instructions

Usage:
```bash
# Extract and run setup script
cd msvc-bundle
setup.bat          # CMD
.\setup.ps1        # PowerShell
source setup.sh    # Bash/WSL

# Now cl, link, nmake are available
cl /nologo test.c
```

#### List Versions

```bash
msvc-kit list              # Show installed versions
msvc-kit list --available  # Show available versions from Microsoft
```

#### Clean Up

```bash
msvc-kit clean --msvc-version 14.44   # Remove specific MSVC version
msvc-kit clean --sdk-version 10.0.26100.0  # Remove specific SDK version
msvc-kit clean --all                  # Remove all installed versions
msvc-kit clean --all --cache          # Also clear download cache
```

`clean` is manifest-driven: it removes only recorded files whose bytes still
match their install-time SHA256. Modified or unrecorded files are kept and
reported. `--cache` is an explicit, separate deletion of the download cache.

#### Verify and Repair

```bash
msvc-kit verify                       # Check installed tree against its manifest
msvc-kit verify --format json         # Machine-readable differences
msvc-kit repair                       # Replay cached payloads for damaged/missing files
```

`verify` reports `missing`, `modified` and `extra` files within the selected
installation's own directory tree and exits non-zero when differences exist.
`repair` requires the recorded source payloads in the local `downloads/` cache;
it refuses to run when a payload is absent or does not match its recorded
digest.

#### Content-Addressed Cache

```bash
msvc-kit cache import path/to/payload.vsix   # SHA-256 keyed blob import (re-runnable)
msvc-kit cache verify                        # Re-hash every blob; quarantine mismatches
msvc-kit cache verify <digest>               # Verify one digest
msvc-kit cache gc                            # Dry run: report unreferenced blobs only
msvc-kit cache gc --apply                    # Actually delete unreferenced blobs
```

`cache gc` is dry-run by default; deletion requires `--apply`. The blob store
lives next to the configured manifest cache. GC refuses to sweep when the pins
file is unreadable, retains young blobs, and never follows symlinks or junctions
out of the store.

#### Configuration

Config file (Windows): `%APPDATA%\loonghao\msvc-kit\config\config.toml`

```bash
msvc-kit config                        # Show current config
msvc-kit config --set-dir C:\msvc-kit  # Set install directory
msvc-kit config --set-msvc 14.44       # Set default MSVC version
msvc-kit config --set-sdk 10.0.26100.0 # Set default SDK version
msvc-kit config --set-vs-channel 2022  # Set default Visual Studio channel
msvc-kit config --reset                # Reset to defaults
```

`msvc-kit config` prints the configuration file it resolved and the cache
directory in use. See [Default paths](#default-paths) for the platform
locations.

Portable mode keeps `config.toml` next to the executable, and `--config` points a
single run at any file or directory:

```bash
msvc-kit config --portable                    # config.toml next to msvc-kit.exe
msvc-kit config --no-portable                 # back to the per-user directory
msvc-kit --config D:\portable\my.toml config  # use a specific file
```

#### Print Environment Variables

```bash
msvc-kit env                  # Print as shell script
msvc-kit env --format json    # Print as JSON
```

### Environment Variables

| Variable | Scope | Effect |
|----------|-------|--------|
| `MSVC_KIT_DIR` | CLI + library | Overrides the installation directory |
| `MSVC_KIT_CONFIG` | CLI + library | Selects the configuration file or directory |
| `MSVC_KIT_PORTABLE` | CLI + library | `1`, `true`, `yes` or `on` enables portable mode for a single run |
| `MSVC_KIT_VS_CHANNEL` | CLI + library | Pins the Visual Studio channel (`17`, `2022`, `auto`, …) |
| `MSVC_KIT_INNER_PROGRESS` | CLI + library | Detailed extraction progress |
| `MSVC_KIT_INSTALL_DIR`, `MSVC_KIT_MSVC_VERSION`, `MSVC_KIT_SDK_VERSION`, `MSVC_KIT_PARALLEL_DOWNLOADS`, `MSVC_KIT_VERIFY_HASHES`, `MSVC_KIT_DRY_RUN`, `MSVC_KIT_INCLUDE_COMPONENTS`, `MSVC_KIT_EXCLUDE_PATTERNS` | library only | Read by `DownloadOptions::default()`; the CLI builds its options from flags and the configuration file instead |

Two global flags apply to every subcommand: `--config <PATH>` points a single
run at another configuration file or directory, and `--verbose` raises the log
level to `debug`.

#### Self-Update

```bash
# Check for updates without installing
msvc-kit update --check

# Update to the latest version
msvc-kit update

# Update to a specific version
msvc-kit update --version 0.2.5
```

The self-update feature is powered by [axoupdater](https://github.com/axodotdev/axoupdater) and queries GitHub Releases directly. It is compatible with both cargo-dist and custom release workflows. During installation, msvc-kit pins the update to the current install root and verifies that the updated executable reports the expected version before declaring success. The `self-update` feature is enabled by default and can be disabled with `--no-default-features` at build time.

#### Install MSVC into Visual Studio (UBT Discovery)

Unreal Build Tool (UBT) discovers MSVC toolchains by scanning Visual Studio's
installation directory. When msvc-kit downloads a toolchain to a custom
location (e.g. `C:\msvc-kit\14.36`), UBT cannot find it. The
`install-into-vs` subcommand copies the toolchain files into VS's toolchain
directory, making them visible to UBT.

```bash
# Check VS instances and their registered MSVC versions
msvc-kit install-into-vs --check

# Install a specific downloaded toolchain into VS
msvc-kit install-into-vs --dir C:\msvc-kit\14.36

# Auto-detect and install the latest downloaded toolchain
msvc-kit install-into-vs --auto
```

> ⚠️  This command usually requires administrator privileges because it writes
> to `C:\Program Files (x86)\Microsoft Visual Studio\...`.

**UE 5.2 + MSVC 14.36 CI Integration Example:**

When building Unreal Engine plugins via GitHub Actions self-hosted runners,
msvc-kit can provision the exact MSVC version required by the engine:

```yaml
- name: Ensure MSVC 14.36 toolchain
  shell: pwsh
  run: |
    $msvcKitExe = "C:\msvc-kit\bin\msvc-kit.exe"
    $msvcTargetDir = "C:\msvc-kit\14.36"

    # Download if not cached
    if (-not (Test-Path "$msvcTargetDir\VC\Tools\MSVC")) {
      & $msvcKitExe download --msvc-version 14.36 --no-sdk --dir $msvcTargetDir --arch x64
    }

    # Activate toolchain for this job
    $envScript = & $msvcKitExe setup --script --shell powershell --dir $msvcTargetDir
    if ($LASTEXITCODE -ne 0) { throw "msvc-kit setup failed" }
    Invoke-Expression ($envScript -join "`n")

    # Install into VS for UBT discovery (requires admin)
    & $msvcKitExe install-into-vs --dir $msvcTargetDir
```

### Default paths

| Path | Windows | Linux | macOS |
|------|---------|-------|-------|
| Installation root | `%LOCALAPPDATA%\loonghao\msvc-kit\data` | `$XDG_DATA_HOME/msvc-kit` (default `~/.local/share/msvc-kit`) | `~/Library/Application Support/com.loonghao.msvc-kit` |
| Configuration file | `%APPDATA%\loonghao\msvc-kit\config\config.toml` | `$XDG_CONFIG_HOME/msvc-kit/config.toml` (default `~/.config/msvc-kit/config.toml`) | `~/Library/Application Support/com.loonghao.msvc-kit/config.toml` |
| Cache root | `%LOCALAPPDATA%\loonghao\msvc-kit\cache` | `$XDG_CACHE_HOME/msvc-kit` (default `~/.cache/msvc-kit`) | `~/Library/Caches/com.loonghao.msvc-kit` |

The cache root holds the manifest cache (`<cache root>/manifests/`). It follows
the installation root: `MSVC_KIT_DIR`, `config --set-dir` and an explicit
`cache_dir` in the TOML all relocate it.

### Caching & Progress

| Cache Type | Location | Description |
|------------|----------|-------------|
| Download index | `<install dir>/downloads/{msvc\|sdk}/.../index.db` | redb database for tracking download status |
| Manifest cache | `<cache root>/manifests/` | Cached VS manifests with ETag/Last-Modified; follows `MSVC_KIT_DIR` and `config --set-dir` |
| Extraction markers | `<install dir>/.msvc-kit-extracted/` | Skip already-extracted packages |

- **Progress display**: Single-line spinner by default. Set `MSVC_KIT_INNER_PROGRESS=1` for detailed file progress.
- **Skip logic**: Downloads are skipped when:
  - `cached`: File exists in index with matching hash
  - `304`: Server returns Not Modified (ETag/Last-Modified match)
  - `size match`: File size matches expected (best-effort, noted in code)

### TLS Backend Configuration

By default, msvc-kit uses `native-tls` (SChannel on Windows) to avoid requiring `cmake` and `NASM` during compilation. This resolves the [aws-lc-sys build issue](https://github.com/loonghao/msvc-kit/issues/44).

| Feature | TLS Backend | Build Requirements | Default |
|---------|-------------|--------------------|---------|
| `native-tls` | Platform native (SChannel/OpenSSL) | None | ✓ |
| `rustls-tls` | rustls + aws-lc-rs | cmake, NASM | - |

```toml
# Default: native-tls (recommended, no extra build deps)
[dependencies]
msvc-kit = "0.2"

# Or explicitly choose a TLS backend:
msvc-kit = { version = "0.2", default-features = false, features = ["native-tls"] }

# Use rustls instead (requires cmake + NASM on Windows):
msvc-kit = { version = "0.2", default-features = false, features = ["rustls-tls"] }
```

### Library Usage

```toml
[dependencies]
msvc-kit = "0.2"
```

```rust
use msvc_kit::{
    download_msvc, download_sdk, extract_and_finalize_msvc, extract_and_finalize_sdk,
    setup_environment, DownloadOptions,
};
use msvc_kit::{list_available_versions, Architecture};

#[tokio::main]
async fn main() -> msvc_kit::Result<()> {
    // List available versions from Microsoft
    let versions = list_available_versions().await?;
    println!("Latest MSVC: {:?}", versions.latest_msvc);
    println!("Latest SDK: {:?}", versions.latest_sdk);

    // Download with builder pattern
    let options = DownloadOptions::builder()
        .target_dir("C:/msvc-kit")
        .arch(Architecture::X64)
        .build();

    let mut msvc = download_msvc(&options).await?;
    let sdk = download_sdk(&options).await?;
    extract_and_finalize_msvc(&mut msvc).await?;
    extract_and_finalize_sdk(&sdk).await?;
    let env = setup_environment(&msvc, Some(&sdk))?;

    println!("cl.exe: {:?}", env.cl_exe_path());
    Ok(())
}
```

See [Library API Documentation](docs/api/library.md) for full API reference.

### Architecture Support

| Architecture | Host | Target | Description |
|--------------|------|--------|-------------|
| `x64` | ✓ | ✓ | 64-bit x86 |
| `x86` | ✓ | ✓ | 32-bit x86 |
| `arm64` | ✓ | ✓ | ARM64 |
| `arm` | - | ✓ | ARM 32-bit (target only) |

### License

MIT License - see `LICENSE`.

**Important: Microsoft Software License Notice**

The MSVC compiler and Windows SDK downloaded by this tool are property of Microsoft
and subject to [Microsoft Visual Studio License Terms](https://visualstudio.microsoft.com/license-terms/).

- **msvc-kit** itself is MIT licensed
- MSVC Build Tools and Windows SDK are **NOT redistributable** - users must download them directly
- By using `msvc-kit download` or `msvc-kit bundle --accept-license`, you agree to Microsoft's license terms
- This tool automates the download process; it does not redistribute Microsoft software
