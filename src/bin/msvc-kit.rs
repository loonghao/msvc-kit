//! msvc-kit CLI - Portable MSVC Build Tools installer and manager

use std::path::PathBuf;
use std::process::Command as ProcessCommand;

use clap::{Args, CommandFactory, Parser, Subcommand};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

use msvc_kit::bundle::{generate_bundle_scripts, save_bundle_scripts, BundleLayout};
use msvc_kit::doctor::{doctor_with_sdk_root, DoctorOptions};
use msvc_kit::env::generate_activation_script;
use msvc_kit::query::{QueryComponent, QueryOptions, QueryProperty};
use msvc_kit::toolchain::{resolve_toolchain_with_sdk_root, ToolchainRequest};
use msvc_kit::toolchain_lock::{record_installation, ToolchainLock};
use msvc_kit::version::{list_installed_msvc, list_installed_sdk, Architecture};
use msvc_kit::vs_channel::{parse_channel_selector, VsChannelSelection};
use msvc_kit::{
    download_msvc, download_sdk, generate_script, get_env_vars, load_config,
    query_installation_with_sdk_root, save_config, DownloadOptions, MsvcComponent, MsvcKitConfig,
    ScriptContext, ShellType,
};

/// The blob store root lives next to the manifest cache under the
/// configured cache directory.
fn blob_store_root(config: &MsvcKitConfig) -> std::path::PathBuf {
    config
        .manifest_cache_dir()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("msvc-kit-cache"))
}

/// Resolve the Visual Studio channel for a command.
///
/// Precedence: command line flag > `MSVC_KIT_VS_CHANNEL` > config file > auto.
fn resolve_vs_channel(
    flag: Option<String>,
    config: &MsvcKitConfig,
) -> anyhow::Result<Option<String>> {
    let selected = flag
        .or_else(|| std::env::var(msvc_kit::VS_CHANNEL_ENV_VAR).ok())
        .filter(|value| !value.trim().is_empty())
        .or_else(|| config.default_vs_channel.clone());

    match selected {
        Some(value) => Ok(Some(validate_vs_channel(&value)?)),
        None => Ok(None),
    }
}

/// Validate a channel selector early so typos fail before any network call
fn validate_vs_channel(selector: &str) -> anyhow::Result<String> {
    parse_channel_selector(selector)
        .map_err(|e| anyhow::anyhow!(e))?
        .map(|spec| spec.major.to_string())
        // "auto"/"latest" resolve to no pinned channel
        .map(Ok)
        .unwrap_or_else(|| Ok("auto".to_string()))
}

/// Human readable description of an optional channel selector
fn describe_vs_channel(selector: Option<&str>) -> String {
    match selector.and_then(|value| parse_channel_selector(value).ok().flatten()) {
        Some(spec) => spec.display_name(),
        None => "auto (newest available channel)".to_string(),
    }
}

/// Explain why the current configuration file location was chosen
fn print_clean_report(report: &msvc_kit::installer::maintenance::CleanReport) {
    println!(
        "removed {} file(s), {} already missing, {} kept (modified or unowned)",
        report.removed,
        report.already_missing,
        report.kept_modified.len()
    );
    if !report.manifests_removed.is_empty() {
        println!(
            "retired manifest(s): {}",
            report.manifests_removed.join(", ")
        );
    }
    for path in &report.kept_modified {
        println!("kept modified: {path}");
    }
    for error in &report.errors {
        eprintln!("error: {error}");
    }
}

fn print_installed_diff(diff: &msvc_kit::installer::lock_v2::InstalledDiff) {
    use msvc_kit::installer::lock_v2::InstalledDiff;
    match diff {
        InstalledDiff::Modified { path } => println!("modified: {path}"),
        InstalledDiff::Missing { path } => println!("missing:  {path}"),
        InstalledDiff::Extra { path } => println!("extra:    {path}"),
    }
}

fn describe_config_source(config_flag: bool) -> &'static str {
    if config_flag {
        "--config"
    } else if std::env::var_os(msvc_kit::CONFIG_ENV_VAR).is_some() {
        msvc_kit::CONFIG_ENV_VAR
    } else if msvc_kit::config::is_portable_mode() {
        "portable mode, next to the executable"
    } else {
        "per-user configuration directory"
    }
}

fn infer_self_update_install_root(exe_path: &std::path::Path) -> Option<PathBuf> {
    let exe_dir = exe_path.parent()?;
    if exe_dir.file_name().is_some_and(|name| name == "bin") {
        return exe_dir.parent().map(std::path::Path::to_path_buf);
    }

    Some(exe_dir.to_path_buf())
}

fn updated_executable_candidates(
    original_exe: &std::path::Path,
    install_root: &std::path::Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(name) = original_exe.file_name() {
        for candidate in [
            original_exe.to_path_buf(),
            install_root.join("bin").join(name),
            install_root.join(name),
        ] {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

fn parse_msvc_kit_version(output: &str) -> Option<&str> {
    let mut parts = output.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (Some("msvc-kit"), Some(version), None) => Some(version),
        _ => None,
    }
}

fn verify_updated_executable(
    original_exe: &std::path::Path,
    install_root: &std::path::Path,
    expected_version: &str,
) -> Result<PathBuf, String> {
    let mut errors = Vec::new();
    for candidate in updated_executable_candidates(original_exe, install_root) {
        if !candidate.exists() {
            errors.push(format!("{} does not exist", candidate.display()));
            continue;
        }

        let output = ProcessCommand::new(&candidate)
            .arg("--version")
            .output()
            .map_err(|e| format!("failed to run {} --version: {}", candidate.display(), e))?;

        if !output.status.success() {
            errors.push(format!(
                "{} --version exited with {:?}",
                candidate.display(),
                output.status.code()
            ));
            continue;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let actual = parse_msvc_kit_version(stdout.trim()).ok_or_else(|| {
            format!(
                "{} --version returned unexpected output: {}",
                candidate.display(),
                stdout.trim()
            )
        })?;

        if actual == expected_version {
            return Ok(candidate);
        }

        errors.push(format!(
            "{} reports version {}, expected {}",
            candidate.display(),
            actual,
            expected_version
        ));
    }

    Err(format!(
        "updated executable verification failed: {}",
        errors.join("; ")
    ))
}

/// Portable MSVC Build Tools installer and manager
#[derive(Parser)]
#[command(name = "msvc-kit")]
#[command(author = "loonghao <hal.long@outlook.com>")]
#[command(version)]
#[command(about = "Download and manage MSVC compiler and Windows SDK", long_about = None)]
struct Cli {
    /// Enable verbose output
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Configuration file path (directory or file; overrides portable mode and
    /// `MSVC_KIT_CONFIG`)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

/// Shared selection rules for activation, inspection, diagnostics and child processes.
#[derive(Args, Debug)]
struct ToolchainArgs {
    #[arg(short, long)]
    dir: Option<PathBuf>,
    #[arg(short, long)]
    arch: Option<String>,
    #[arg(long)]
    host_arch: Option<String>,
    #[arg(long)]
    msvc_version: Option<String>,
    #[arg(long)]
    sdk_version: Option<String>,
    /// Existing Windows Kits/10 root for inspection or execution; never installed or copied.
    #[arg(long)]
    sdk_dir: Option<PathBuf>,
    /// Use exact versions and architectures recorded in a portable toolchain lock.
    #[arg(long)]
    lockfile: Option<PathBuf>,
}

impl ToolchainArgs {
    fn request(&self, config: &MsvcKitConfig) -> anyhow::Result<ToolchainRequest> {
        let install_dir = self
            .dir
            .clone()
            .unwrap_or_else(|| config.install_dir.clone());
        if let Some(path) = &self.lockfile {
            let lock = ToolchainLock::load(path)?;
            for (requested, selected) in [
                (&self.msvc_version, &lock.msvc_version),
                (&self.sdk_version, &lock.sdk_version),
            ] {
                if let Some(requested) = requested {
                    if !msvc_kit::version::version_matches(selected, requested) {
                        anyhow::bail!(
                            "Version {requested} conflicts with locked version {selected}"
                        );
                    }
                }
            }
            if self
                .arch
                .as_ref()
                .map(|arch| arch.parse::<Architecture>())
                .transpose()
                .map_err(anyhow::Error::msg)?
                .is_some_and(|arch| arch != lock.arch)
                || self
                    .host_arch
                    .as_ref()
                    .map(|arch| arch.parse::<Architecture>())
                    .transpose()
                    .map_err(anyhow::Error::msg)?
                    .is_some_and(|arch| arch != lock.host_arch)
            {
                anyhow::bail!("Architecture conflicts with toolchain lock");
            }
            return Ok(lock.request(install_dir));
        }
        Ok(ToolchainRequest {
            install_dir,
            arch: self
                .arch
                .as_ref()
                .map(|arch| arch.parse())
                .transpose()
                .map_err(anyhow::Error::msg)?
                .unwrap_or(config.default_arch),
            host_arch: self
                .host_arch
                .as_ref()
                .map(|arch| arch.parse())
                .transpose()
                .map_err(anyhow::Error::msg)?
                .unwrap_or_else(Architecture::host),
            msvc_version: self
                .msvc_version
                .clone()
                .or_else(|| config.default_msvc_version.clone()),
            sdk_version: self
                .sdk_version
                .clone()
                .or_else(|| config.default_sdk_version.clone()),
        })
    }
}

#[derive(Subcommand)]
enum CacheAction {
    /// Import files into the content-addressed blob store (re-runnable)
    Import {
        /// Files to import
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Verify blobs (re-hash; quarantine mismatches)
    Verify {
        /// Digests to verify; default: all blobs in the store
        #[arg(value_name = "DIGEST")]
        digests: Vec<String>,
    },
    /// Garbage-collect unreferenced blobs
    Gc {
        /// Actually delete unreferenced blobs (default: dry-run report only)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Download MSVC and/or Windows SDK components
    Download {
        /// MSVC version to download (default: latest)
        #[arg(long)]
        msvc_version: Option<String>,

        /// Windows SDK version to download (default: latest)
        #[arg(long)]
        sdk_version: Option<String>,

        /// Target directory for installation
        #[arg(short = 't', long, visible_short_alias = 'd', visible_alias = "dir")]
        target: Option<PathBuf>,

        /// Target architecture (x64, x86, arm64)
        #[arg(short, long)]
        arch: Option<String>,

        /// Compiler host architecture (default: current machine)
        #[arg(long)]
        host_arch: Option<String>,

        /// Enforce an exact toolchain lock and recorded source payload hashes.
        #[arg(long)]
        lockfile: Option<PathBuf>,

        /// Skip MSVC download
        #[arg(long)]
        no_msvc: bool,

        /// Skip Windows SDK download
        #[arg(long)]
        no_sdk: bool,

        /// Skip hash verification
        #[arg(long)]
        no_verify: bool,

        /// Max parallel downloads
        #[arg(long)]
        parallel_downloads: Option<usize>,

        /// Include optional MSVC components (spectre, mfc, atl, asan, uwp, custom:<pattern>)
        /// Can be specified multiple times
        #[arg(long = "include-component", value_name = "COMPONENT")]
        include_components: Vec<String>,

        /// Exclude packages matching pattern (case-insensitive substring match)
        /// Can be specified multiple times
        #[arg(long = "exclude-pattern", value_name = "PATTERN")]
        exclude_patterns: Vec<String>,

        /// Visual Studio channel to discover packages from (18/2026/17/2022, default: auto)
        #[arg(long, value_name = "CHANNEL")]
        vs_channel: Option<String>,

        /// Pruning profile applied to the staged tree before commit (full, portable, minimal, custom)
        #[arg(long, value_name = "PROFILE", default_value = "full")]
        prune_profile: String,
    },

    /// Preview what an install would do, without downloading payloads or writing the target
    Plan {
        /// MSVC version to plan (default: latest)
        #[arg(long)]
        msvc_version: Option<String>,

        /// Windows SDK version to plan (default: latest)
        #[arg(long)]
        sdk_version: Option<String>,

        /// Target directory for installation
        #[arg(short = 't', long, visible_short_alias = 'd', visible_alias = "dir")]
        target: Option<PathBuf>,

        /// Target architecture (x64, x86, arm64)
        #[arg(short, long)]
        arch: Option<String>,

        /// Compiler host architecture (default: current machine)
        #[arg(long)]
        host_arch: Option<String>,

        /// Skip MSVC planning
        #[arg(long)]
        no_msvc: bool,

        /// Skip Windows SDK planning
        #[arg(long)]
        no_sdk: bool,

        /// Include optional MSVC components (spectre, mfc, atl, asan, uwp, custom:<pattern>)
        /// Can be specified multiple times
        #[arg(long = "include-component", value_name = "COMPONENT")]
        include_components: Vec<String>,

        /// Exclude packages matching pattern (case-insensitive substring match)
        /// Can be specified multiple times
        #[arg(long = "exclude-pattern", value_name = "PATTERN")]
        exclude_patterns: Vec<String>,

        /// Visual Studio channel to discover packages from (18/2026/17/2022, default: auto)
        #[arg(long, value_name = "CHANNEL")]
        vs_channel: Option<String>,

        /// Build profile driving the dependency-resolved package set
        /// (c-native, cpp-native, cpp-desktop, cpp-mfc, cpp-spectre, cross-arm64)
        #[arg(long, value_name = "PROFILE")]
        profile: Option<String>,

        /// Output format: text (human) or json (machine, stdout only)
        #[arg(long, default_value = "text")]
        format: String,

        /// Write the plan document to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,

        /// Bypass the persistent manifest cache: fetch manifests into a fresh
        /// temp directory and never read or write the normal cache location.
        #[arg(long)]
        no_cache: bool,
    },

    /// Apply an install plan produced by `msvc-kit plan`
    ///
    /// The plan's identity and observations are verified first; a plan with
    /// blocking conflicts is refused, and a plan whose manifest snapshot,
    /// cached payloads or free space no longer match is reported as stale.
    Apply {
        /// Path to the plan JSON file
        #[arg(value_name = "PLAN_FILE")]
        plan_file: PathBuf,

        /// Verify the plan and its observations without installing
        #[arg(long)]
        check_only: bool,

        /// Pruning profile applied to the staged tree before commit (full, portable, minimal, custom)
        #[arg(long, value_name = "PROFILE", default_value = "full")]
        prune_profile: String,
    },

    /// Content-addressed blob cache operations (import, verify, gc)
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },

    /// Setup environment variables for MSVC toolchain
    Setup {
        #[command(flatten)]
        selection: ToolchainArgs,

        /// Generate activation script instead of modifying environment
        #[arg(long)]
        script: bool,

        /// Shell type for script (cmd, powershell, bash)
        #[arg(long, default_value = "powershell")]
        shell: String,

        /// Anchor the generated script's install root at PATH instead of the install directory (requires --script)
        ///
        /// PATH is used verbatim, so it can be a directory (`D:\build\runtime`) or a
        /// shell placeholder such as `%~dp0runtime` (CMD), `$PSScriptRoot\runtime`
        /// (PowerShell) or `$SCRIPT_DIR/runtime` (Bash).
        #[arg(long, requires = "script", value_name = "PATH")]
        portable_root: Option<String>,

        /// Write to Windows registry (persistent)
        #[arg(long)]
        persistent: bool,
    },

    /// List installed versions
    List {
        /// Installation directory
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// Show available versions from Microsoft
        #[arg(long)]
        available: bool,

        /// Visual Studio channel to query (18/2026/17/2022, default: auto)
        #[arg(long, value_name = "CHANNEL")]
        vs_channel: Option<String>,
    },

    /// Remove installed versions
    Clean {
        /// Installation directory
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// MSVC version to remove
        #[arg(long)]
        msvc_version: Option<String>,

        /// SDK version to remove
        #[arg(long)]
        sdk_version: Option<String>,

        /// Remove all installed versions
        #[arg(long)]
        all: bool,

        /// Also remove downloaded cache
        #[arg(long)]
        cache: bool,
    },

    /// Verify an installed selection against its manifest
    #[command(alias = "check")]
    Verify {
        /// Installation directory
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// Installed manifest id (default: latest)
        #[arg(long)]
        install: Option<String>,

        /// Output format: text or json
        #[arg(long, default_value = "text")]
        format: String,
    },

    /// Repair an installed selection from its recorded payloads
    Repair {
        /// Installation directory
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// Installed manifest id (default: latest)
        #[arg(long)]
        install: Option<String>,
    },

    /// Show current configuration
    Config {
        /// Set installation directory
        #[arg(long)]
        set_dir: Option<PathBuf>,

        /// Set default MSVC version
        #[arg(long)]
        set_msvc: Option<String>,

        /// Set default SDK version
        #[arg(long)]
        set_sdk: Option<String>,

        /// Set default Visual Studio channel (18/2026/17/2022/auto)
        #[arg(long)]
        set_vs_channel: Option<String>,

        /// Reset configuration to defaults
        #[arg(long)]
        reset: bool,

        /// Store the configuration file next to the msvc-kit executable (portable mode)
        #[arg(long, conflicts_with = "no_portable")]
        portable: bool,

        /// Leave portable mode and use the per-user configuration directory again
        #[arg(long)]
        no_portable: bool,
    },

    /// Print environment variables for shell integration
    Env {
        #[command(flatten)]
        selection: ToolchainArgs,

        /// Output format (shell, json)
        #[arg(short, long, default_value = "shell")]
        format: String,
    },

    /// Query installed components for paths, environment variables, and tool locations
    Query {
        #[command(flatten)]
        selection: ToolchainArgs,

        /// Component to query (all, msvc, sdk)
        #[arg(long, default_value = "all")]
        component: String,

        /// Property to retrieve (all, path, env, tools, version, include, lib)
        #[arg(short, long, default_value = "all")]
        property: String,

        /// Output format (text, json)
        #[arg(short, long, default_value = "text")]
        format: String,
    },

    /// Check required tools, headers and libraries without installing anything
    Doctor {
        #[command(flatten)]
        selection: ToolchainArgs,
        /// Compile and link a temporary Windows C++/resource probe
        #[arg(long)]
        compile: bool,
        #[arg(short, long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },

    /// Run a command with the selected toolchain in an isolated child environment
    Run {
        #[command(flatten)]
        selection: ToolchainArgs,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<std::ffi::OsString>,
    },

    /// Record exact installed versions and available verified source provenance
    Lock {
        #[command(flatten)]
        selection: ToolchainArgs,
        #[arg(short, long, default_value = "msvc-kit.lock.json")]
        output: PathBuf,
    },

    /// Write a CMake toolchain file for Ninja builds (use inside msvc-kit run)
    Cmake {
        #[command(flatten)]
        selection: ToolchainArgs,
        #[arg(short, long)]
        output: PathBuf,
    },

    /// Install a downloaded MSVC toolchain into Visual Studio (UBT discovery)
    InstallIntoVs {
        /// Downloaded MSVC toolchain directory (e.g. C:\msvc-kit\14.36)
        #[arg(short, long)]
        dir: Option<PathBuf>,

        /// Only check installed VS instances and registered MSVC versions
        #[arg(long)]
        check: bool,

        /// Auto-detect latest downloaded toolchain in the config install dir
        #[arg(long)]
        auto: bool,
    },

    /// Create a portable bundle with MSVC toolchain (downloads components locally)
    Bundle {
        /// Output directory for the bundle
        #[arg(short, long, default_value = "./msvc-bundle")]
        output: PathBuf,

        /// Target architecture (x64, x86, arm64)
        #[arg(short, long, default_value = "x64")]
        arch: String,

        /// Host architecture for cross-compilation (x64, x86, arm64)
        /// Defaults to current system architecture
        #[arg(long)]
        host_arch: Option<String>,

        /// MSVC version to download (default: latest)
        #[arg(long)]
        msvc_version: Option<String>,

        /// Windows SDK version to download (default: latest)
        #[arg(long)]
        sdk_version: Option<String>,

        /// Visual Studio channel to discover packages from (18/2026/17/2022, default: auto)
        #[arg(long, value_name = "CHANNEL")]
        vs_channel: Option<String>,

        /// Accept Microsoft license terms (required)
        #[arg(long)]
        accept_license: bool,

        /// Create a zip archive of the bundle
        #[arg(long)]
        zip: bool,
    },

    #[cfg(feature = "self-update")]
    /// Update msvc-kit to the latest version
    Update {
        /// Check for updates without installing
        #[arg(long)]
        check: bool,

        /// Update to a specific version
        #[arg(long)]
        version: Option<String>,
    },
}

fn main() -> anyhow::Result<()> {
    // The CLI's async state machine aggregates every subcommand branch, so
    // adding a maintenance command can push it past Windows' 1 MiB default
    // thread stack (every invocation, even `--help`, then dies with
    // 0xC00000FD before clap runs). Run that state machine on an explicit
    // larger stack; the tokio worker threads keep their normal stacks.
    std::thread::Builder::new()
        .name("msvc-kit-main".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .expect("failed to spawn msvc-kit main thread")
        .join()
        .expect("msvc-kit main thread panicked")
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // `--config` is global: it applies to every subcommand, including the ones
    // that load or persist configuration internally.
    let config_flag = cli.config.clone();
    if let Some(ref path) = config_flag {
        msvc_kit::config::set_config_path_override(path.clone());
    }

    // Initialize logging
    let filter = if cli.verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::new("info")
    };

    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(filter)
        .init();

    // Only intentional configuration creation may select an absent explicit file.
    let explicit_config =
        config_flag.is_some() || std::env::var_os(msvc_kit::config::CONFIG_ENV_VAR).is_some();
    let creates_config = matches!(&cli.command, Some(Commands::Config {
        set_dir, set_msvc, set_sdk, set_vs_channel, reset, portable, no_portable,
    }) if set_dir.is_some() || set_msvc.is_some() || set_sdk.is_some()
        || set_vs_channel.is_some() || *reset || *portable || *no_portable);
    if explicit_config && !creates_config && !msvc_kit::config::get_config_path().is_file() {
        anyhow::bail!("Explicit configuration file is missing or is not a file");
    }
    // Invalid explicit configuration must not change installation/cache roots.
    let mut config = match load_config() {
        Ok(config) => config,
        Err(e)
            if config_flag.is_some()
                || std::env::var_os(msvc_kit::config::CONFIG_ENV_VAR).is_some() =>
        {
            return Err(e.into());
        }
        Err(e) => {
            eprintln!("Warning: using default configuration: {e}");
            MsvcKitConfig::default()
        }
    };

    // Handle the case where no subcommand is provided (for winget compatibility)
    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            // Print help and exit with code 0 for winget validation
            Cli::command().print_help().unwrap();
            return Ok(());
        }
    };

    match command {
        Commands::Download {
            msvc_version,
            sdk_version,
            target,
            arch,
            host_arch,
            lockfile,
            no_msvc,
            no_sdk,
            no_verify,
            parallel_downloads,
            include_components,
            exclude_patterns,
            vs_channel,
            prune_profile,
        } => {
            let target_dir = target.unwrap_or_else(|| config.install_dir.clone());
            let prune = msvc_kit::PruningProfile::parse(&prune_profile)?;
            let locked = lockfile.as_deref().map(ToolchainLock::load).transpose()?;
            let selection = ToolchainArgs {
                dir: Some(target_dir.clone()),
                arch,
                host_arch,
                msvc_version,
                sdk_version,
                sdk_dir: None,
                lockfile,
            };
            let request = selection.request(&config)?;
            let arch = request.arch;

            let _installation_lock = if no_msvc && no_sdk {
                None
            } else {
                Some(msvc_kit::toolchain_lock::lock_installation(&target_dir)?)
            };

            let include_components = if include_components.is_empty() {
                locked
                    .as_ref()
                    .and_then(|lock| {
                        lock.receipts
                            .iter()
                            .find(|receipt| receipt.component == "msvc")
                    })
                    .map(|receipt| receipt.components.clone())
                    .unwrap_or_default()
            } else {
                include_components
            };
            let receipt_channel = locked.as_ref().and_then(|lock| {
                lock.receipts
                    .iter()
                    .find_map(|receipt| receipt.vs_channel.clone())
            });
            if let (Some(requested), Some(recorded)) = (&vs_channel, &receipt_channel) {
                if validate_vs_channel(requested)? != validate_vs_channel(recorded)? {
                    anyhow::bail!("Visual Studio channel conflicts with toolchain lock");
                }
            }
            // Parse component strings into MsvcComponent enum values
            let components = include_components
                .iter()
                .filter_map(|s| {
                    s.parse::<MsvcComponent>()
                        .map_err(|e| eprintln!("Warning: {}", e))
                        .ok()
                })
                .collect();

            let options = DownloadOptions {
                // VS package identifiers use the toolset family; the lock is checked
                // against the full extracted version and source hashes below.
                msvc_version: request.msvc_version.clone().map(|version| {
                    if version.split('.').count() >= 3 {
                        version.split('.').take(2).collect::<Vec<_>>().join(".")
                    } else {
                        version
                    }
                }),
                sdk_version: request.sdk_version.clone(),
                target_dir: target_dir.clone(),
                arch,
                host_arch: Some(request.host_arch),
                verify_hashes: !no_verify,
                parallel_downloads: parallel_downloads.unwrap_or(config.parallel_downloads),
                http_client: None,
                progress_handler: None,
                cache_manager: None,
                vs_channel: resolve_vs_channel(vs_channel.or(receipt_channel), &config)?,
                manifest_cache_dir: Some(config.manifest_cache_dir()),
                dry_run: false,
                include_components: components,
                exclude_patterns,
            };
            println!(
                "Visual Studio channel: {}",
                describe_vs_channel(options.vs_channel.as_deref())
            );

            println!("msvc-kit - Downloading MSVC Build Tools\n");
            println!("Target directory: {}", target_dir.display());
            println!("Architecture: {}", arch);
            println!();

            if !no_msvc {
                println!("Downloading MSVC compiler...");
                let (mut msvc_info, msvc_digests) =
                    msvc_kit::downloader::download_msvc_with_digests(&options).await?;
                if let Some(lock) = &locked {
                    lock.verify_download(&msvc_info).await?;
                }
                println!("Extracting MSVC packages...");
                msvc_kit::installer::extract_and_finalize_msvc_with_digests_and_profile(
                    &mut msvc_info,
                    &msvc_digests,
                    prune,
                )
                .await?;
                if request.msvc_version.as_ref().is_some_and(|version| {
                    version.split('.').count() >= 3 && *version != msvc_info.version
                }) {
                    anyhow::bail!(
                        "Extracted MSVC {} does not match requested exact version",
                        msvc_info.version
                    );
                }
                if locked
                    .as_ref()
                    .is_some_and(|lock| lock.msvc_version != msvc_info.version)
                {
                    anyhow::bail!(
                        "Extracted MSVC {} does not match locked version",
                        msvc_info.version
                    );
                }
                record_installation(
                    &msvc_info,
                    &target_dir,
                    request.host_arch,
                    options.vs_channel.clone(),
                    include_components.clone(),
                )
                .await?;
                println!(
                    "MSVC {} installed to {}",
                    msvc_info.version,
                    target_dir.display()
                );
            }

            if !no_sdk {
                println!("\nDownloading Windows SDK...");
                let (sdk_info, sdk_digests) =
                    msvc_kit::downloader::download_sdk_with_digests(&options).await?;
                if let Some(lock) = &locked {
                    lock.verify_download(&sdk_info).await?;
                }
                println!("Extracting SDK packages...");
                msvc_kit::installer::extract_and_finalize_sdk_with_digests_and_profile(
                    &sdk_info,
                    &sdk_digests,
                    prune,
                )
                .await?;
                record_installation(
                    &sdk_info,
                    &target_dir,
                    request.host_arch,
                    options.vs_channel.clone(),
                    vec![],
                )
                .await?;
                println!(
                    "Windows SDK {} installed to {}",
                    sdk_info.version,
                    target_dir.display()
                );
            }

            println!("\nDownload complete!");
            println!("\nRun 'msvc-kit setup' to configure environment variables.");
            println!(
                "Run 'msvc-kit query --dir {}' to inspect installed paths.",
                target_dir.display()
            );
        }

        Commands::Plan {
            msvc_version,
            sdk_version,
            target,
            arch,
            host_arch,
            no_msvc,
            no_sdk,
            include_components,
            exclude_patterns,
            vs_channel,
            profile,
            format,
            output,
            no_cache,
        } => {
            let target_dir = target.unwrap_or_else(|| config.install_dir.clone());
            let host_arch = host_arch
                .as_ref()
                .map(|arch| arch.parse::<Architecture>())
                .transpose()
                .map_err(anyhow::Error::msg)?;
            let build_profile_for_arch: Option<msvc_kit::BuildProfile> = profile
                .as_deref()
                .and_then(|value| msvc_kit::BuildProfile::parse(value).ok());
            let arch = match arch
                .as_ref()
                .map(|arch| arch.parse::<Architecture>())
                .transpose()
                .map_err(anyhow::Error::msg)?
            {
                Some(arch) => arch,
                None => build_profile_for_arch
                    .and_then(|profile| profile.target_override())
                    .unwrap_or(config.default_arch),
            };
            let components = include_components
                .iter()
                .filter_map(|s| s.parse::<MsvcComponent>().ok())
                .collect();
            // G-8 (R6): `--no-cache` must bypass the persistent manifest cache
            // entirely. We point the manifest cache dir at a fresh temp
            // directory that is deleted when this scope ends, so nothing is
            // read from or written to the normal cache location.
            let no_cache_temp: Option<tempfile::TempDir> = if no_cache {
                Some(tempfile::tempdir()?)
            } else {
                None
            };
            let manifest_cache_dir = match &no_cache_temp {
                Some(dir) => dir.path().to_path_buf(),
                None => config.manifest_cache_dir(),
            };
            let plan_options = msvc_kit::PlanOptions {
                msvc_version: msvc_version.or_else(|| config.default_msvc_version.clone()),
                sdk_version: sdk_version.or_else(|| config.default_sdk_version.clone()),
                target_dir: target_dir.clone(),
                arch,
                host_arch,
                vs_channel: resolve_vs_channel(vs_channel, &config)?,
                include_components: components,
                exclude_patterns,
                manifest_cache_dir,
                include_msvc: !no_msvc,
                include_sdk: !no_sdk,
            };
            let build_profile: Option<msvc_kit::BuildProfile> = profile
                .as_deref()
                .map(msvc_kit::BuildProfile::parse)
                .transpose()
                .map_err(anyhow::Error::msg)?;
            // Large futures are boxed: the main async block's state machine
            // lives on the 1 MB main-thread stack on Windows, and embedding
            // create_install_plan_with_profile's state machine inline pushes
            // it past that limit (stack overflow at startup, even for
            // --version, because main's frame is allocated at entry).
            let plan = match &build_profile {
                Some(profile) => {
                    Box::pin(msvc_kit::create_install_plan_with_profile(
                        &plan_options,
                        profile,
                    ))
                    .await?
                }
                None => Box::pin(msvc_kit::create_install_plan(&plan_options)).await?,
            };
            if !plan.blocking_conflicts.is_empty() {
                eprintln!(
                    "The plan has {} blocking conflict(s):",
                    plan.blocking_conflicts.len()
                );
                for conflict in &plan.blocking_conflicts {
                    eprintln!("  - {conflict}");
                }
                eprintln!("Resolve them and rerun `msvc-kit plan`; apply will refuse this plan.");
            }
            match format.as_str() {
                "json" => {
                    let text = serde_json::to_string_pretty(&plan)?;
                    if let Some(out) = &output {
                        std::fs::write(out, text)?;
                        eprintln!("Plan written to {}", out.display());
                    } else {
                        println!("{text}");
                    }
                }
                _ => {
                    if let Some(out) = &output {
                        let text = serde_json::to_string_pretty(&plan)?;
                        std::fs::write(out, text)?;
                        println!("Plan written to {}", out.display());
                    }
                    println!("{}", plan.summarize());
                    println!("plan_id: {}", plan.plan_id);
                    println!("target: {}", plan.observations.target_root);
                    for warning in &plan.warnings {
                        println!("warning: {warning}");
                    }
                    for conflict in &plan.blocking_conflicts {
                        println!("conflict: {conflict}");
                    }
                    for action in &plan.actions {
                        println!(
                            "  [{}] {} {}{}",
                            action.kind.as_str(),
                            action.id,
                            action.package_id.as_deref().unwrap_or("-"),
                            action
                                .path
                                .as_deref()
                                .map(|path| format!(" -> {path}"))
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }

        Commands::Apply {
            plan_file,
            check_only,
            prune_profile,
        } => {
            let prune = msvc_kit::PruningProfile::parse(&prune_profile)?;
            let plan = msvc_kit::load_and_verify_plan(&plan_file)?;
            println!("Plan {}: {}", plan.plan_id, plan.summarize());

            if !plan.blocking_conflicts.is_empty() {
                anyhow::bail!(
                    "Plan {} has {} blocking conflict(s); apply refused. Rerun `msvc-kit plan` \
                     after resolving them:\n{}",
                    plan.plan_id,
                    plan.blocking_conflicts.len(),
                    plan.blocking_conflicts
                        .iter()
                        .map(|conflict| format!("  - {conflict}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }

            let revalidation =
                msvc_kit::revalidate_plan(&plan, &config.manifest_cache_dir()).await?;
            if revalidation.is_stale() {
                anyhow::bail!(
                    "StaleInstallPlan: plan {} no longer matches the current state:\n{}",
                    plan.plan_id,
                    revalidation
                        .stale_reasons
                        .iter()
                        .map(|reason| format!("  - {reason}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            if check_only {
                println!("Plan is up to date; nothing applied (check-only).");
                return Ok(());
            }

            // Execute the plan with its pinned selection: no re-resolution of
            // latest, no new payloads beyond the plan (spec 04 section 6).
            let target_dir = std::path::PathBuf::from(&plan.observations.target_root);
            let arch = plan
                .request
                .target_arches
                .first()
                .map(|arch| arch.parse::<Architecture>())
                .transpose()
                .map_err(anyhow::Error::msg)?
                .unwrap_or(config.default_arch);
            let host_arch = plan
                .request
                .host_arch
                .parse::<Architecture>()
                .map_err(anyhow::Error::msg)?;
            let components = plan
                .request
                .include_components
                .iter()
                .filter_map(|s| s.parse::<MsvcComponent>().ok())
                .collect();
            let options = DownloadOptions {
                msvc_version: plan.request.msvc_version.clone(),
                sdk_version: plan.request.sdk_version.clone(),
                target_dir: target_dir.clone(),
                arch,
                host_arch: Some(host_arch),
                verify_hashes: true,
                parallel_downloads: config.parallel_downloads,
                http_client: None,
                progress_handler: None,
                cache_manager: None,
                vs_channel: resolve_vs_channel(plan.request.vs_channel.clone(), &config)?,
                manifest_cache_dir: Some(config.manifest_cache_dir()),
                dry_run: false,
                include_components: components,
                exclude_patterns: plan.request.exclude_patterns.clone(),
            };

            let _installation_lock = msvc_kit::toolchain_lock::lock_installation(&target_dir)?;

            if plan.request.include_msvc {
                println!("Applying plan: downloading MSVC payloads...");
                let (mut msvc_info, msvc_digests) =
                    msvc_kit::downloader::download_msvc_with_digests(&options).await?;
                println!("Extracting MSVC packages...");
                msvc_kit::installer::apply_download_with_plan(
                    "msvc",
                    &mut msvc_info,
                    &msvc_digests,
                    &plan,
                    prune,
                )
                .await?;
                if let Some(resolved) = &plan.resolved.msvc_version {
                    let prefix = format!("{resolved}.");
                    if msvc_info.version != *resolved && !msvc_info.version.starts_with(&prefix) {
                        anyhow::bail!(
                            "Extracted MSVC {} does not match planned version {}",
                            msvc_info.version,
                            resolved
                        );
                    }
                }
                record_installation(
                    &msvc_info,
                    &target_dir,
                    host_arch,
                    options.vs_channel.clone(),
                    plan.request.include_components.clone(),
                )
                .await?;
                println!(
                    "MSVC {} installed to {}",
                    msvc_info.version,
                    target_dir.display()
                );
            }

            if plan.request.include_sdk {
                println!("Applying plan: downloading Windows SDK payloads...");
                let (mut sdk_info, sdk_digests) =
                    msvc_kit::downloader::download_sdk_with_digests(&options).await?;
                println!("Extracting Windows SDK packages...");
                msvc_kit::installer::apply_download_with_plan(
                    "sdk",
                    &mut sdk_info,
                    &sdk_digests,
                    &plan,
                    prune,
                )
                .await?;
                record_installation(
                    &sdk_info,
                    &target_dir,
                    host_arch,
                    options.vs_channel.clone(),
                    vec![],
                )
                .await?;
                println!(
                    "Windows SDK {} installed to {}",
                    sdk_info.version,
                    target_dir.display()
                );
            }

            println!("\nPlan {} applied successfully.", plan.plan_id);
        }

        Commands::Cache { action } => match action {
            CacheAction::Import { files } => {
                let store = msvc_kit::BlobStore::open(&blob_store_root(&config))?;
                for file in &files {
                    match store.import_file(file).await? {
                        msvc_kit::ImportOutcome::Imported { digest, size } => {
                            println!("imported {file:?} as {digest} ({size} bytes)");
                        }
                        msvc_kit::ImportOutcome::AlreadyPresent { digest, .. } => {
                            println!("already present: {file:?} -> {digest}");
                        }
                    }
                }
            }
            CacheAction::Verify { digests } => {
                let store = msvc_kit::BlobStore::open(&blob_store_root(&config))?;
                let digests = if digests.is_empty() {
                    store
                        .list_blobs()?
                        .into_iter()
                        .map(|(digest, _)| digest)
                        .collect()
                } else {
                    digests
                };
                let mut intact = 0usize;
                for digest in &digests {
                    if store.verify_blob(digest).await? {
                        intact += 1;
                    } else {
                        println!("quarantined corrupted blob {digest}");
                    }
                }
                println!("{}/{} blobs intact", intact, digests.len());
            }
            CacheAction::Gc { apply } => {
                let store = msvc_kit::BlobStore::open(&blob_store_root(&config))?;
                let report = store.gc(!apply).await?;
                if !apply {
                    println!("dry run - nothing deleted (pass --apply to delete)");
                }
                for (digest, size) in &report.swept {
                    println!("swept {digest} ({size} bytes)");
                }
                for (digest, size) in &report.retained_young {
                    println!("retained (young) {digest} ({size} bytes)");
                }
                for digest in &report.needs_recovery {
                    println!("needs recovery: {digest}");
                }
                for error in &report.errors {
                    println!("error: {error}");
                }
                println!(
                    "{} swept, {} retained, {} errors",
                    report.swept.len(),
                    report.retained_young.len(),
                    report.errors.len()
                );
            }
        },

        Commands::Setup {
            selection,
            script,
            shell,
            portable_root,
            persistent,
        } => {
            let request = selection.request(&config)?;
            let install_dir = request.install_dir.clone();
            let arch = request.arch;
            let env = resolve_toolchain_with_sdk_root(&request, selection.sdk_dir.as_deref())?;

            if script {
                if !env.supports_activation_scripts() {
                    anyhow::bail!("Activation templates require a modern portable layout; use env or run for VS2015, an early SDK or a separate SDK root");
                }
                let shell_type = match shell.to_lowercase().as_str() {
                    "cmd" | "bat" => ShellType::Cmd,
                    "powershell" | "ps1" | "pwsh" => ShellType::PowerShell,
                    "bash" | "sh" => ShellType::Bash,
                    _ => ShellType::detect(),
                };

                // A --portable-root value becomes the install root anchor of the
                // generated script; without it the script carries the resolved
                // install directory.
                let ctx = match portable_root.as_deref().map(str::trim) {
                    Some(root) if !root.is_empty() => ScriptContext::portable_root(
                        PathBuf::from(root),
                        &env.vc_tools_version,
                        &env.windows_sdk_version,
                        arch,
                        request.host_arch,
                    ),
                    Some(_) => {
                        anyhow::bail!("--portable-root requires a non-empty path");
                    }
                    None => ScriptContext::absolute(
                        install_dir.clone(),
                        &env.vc_tools_version,
                        &env.windows_sdk_version,
                        arch,
                        request.host_arch,
                    ),
                };

                let script_content = generate_script(&ctx, shell_type)?;
                println!("{}", script_content);
            } else if persistent {
                #[cfg(windows)]
                {
                    msvc_kit::env::write_to_registry(&env)?;
                    println!("Environment variables written to registry.");
                    println!("Please restart your terminal for changes to take effect.");
                }
                #[cfg(not(windows))]
                {
                    anyhow::bail!("Persistent environment setup is only supported on Windows.");
                }
            } else {
                // Print instructions for temporary setup
                let shell_type = ShellType::detect();
                let _script = generate_activation_script(&env, shell_type)?;

                println!("MSVC Environment Setup\n");
                println!("To activate the MSVC environment, run:\n");

                match shell_type {
                    ShellType::Cmd => {
                        println!("  msvc-kit setup --script --shell cmd > activate.bat");
                        println!("  activate.bat");
                    }
                    ShellType::PowerShell => {
                        println!(
                            "  msvc-kit setup --script --shell powershell | Invoke-Expression"
                        );
                        println!("\nOr save to a file:");
                        println!("  msvc-kit setup --script --shell powershell > activate.ps1");
                        println!("  . .\\activate.ps1");
                    }
                    ShellType::Bash => {
                        println!("  eval \"$(msvc-kit setup --script --shell bash)\"");
                    }
                }

                println!("\nFor persistent setup (Windows only):");
                println!("  msvc-kit setup --persistent");
            }
        }

        Commands::List {
            dir,
            available,
            vs_channel,
        } => {
            let install_dir = dir.unwrap_or_else(|| config.install_dir.clone());

            if available {
                let selection = VsChannelSelection::from_optional(
                    resolve_vs_channel(vs_channel, &config)?.as_deref(),
                )?;
                println!("Fetching available versions from Microsoft...\n");

                let (manifest, channel) = msvc_kit::downloader::VsManifest::fetch_with_selection(
                    selection,
                    &config.manifest_cache_dir(),
                )
                .await?;
                println!("Visual Studio channel: {}\n", channel);

                if let Some(msvc) = manifest.get_latest_msvc_version() {
                    println!("Latest MSVC version: {}", msvc);
                }
                if let Some(sdk) = manifest.get_latest_sdk_version() {
                    println!("Latest Windows SDK version: {}", sdk);
                }
            } else {
                println!("Installed versions in {}\n", install_dir.display());

                let msvc_versions = list_installed_msvc(&install_dir);
                let sdk_versions = list_installed_sdk(&install_dir);

                if msvc_versions.is_empty() && sdk_versions.is_empty() {
                    println!("No installations found.");
                    println!("\nRun 'msvc-kit download' to install MSVC and Windows SDK.");
                } else {
                    if !msvc_versions.is_empty() {
                        println!("MSVC Compiler:");
                        for v in &msvc_versions {
                            println!("  - {}", v);
                        }
                    }

                    if !sdk_versions.is_empty() {
                        println!("\nWindows SDK:");
                        for v in &sdk_versions {
                            println!("  - {}", v);
                        }
                    }
                }
            }
        }

        Commands::Clean {
            dir,
            msvc_version,
            sdk_version,
            all,
            cache,
        } => {
            let install_dir = dir.unwrap_or_else(|| config.install_dir.clone());
            let mut cleaned_any = false;

            if all {
                let report = msvc_kit::installer::maintenance::clean_installation(
                    &install_dir,
                    &msvc_kit::installer::maintenance::CleanSelection::All,
                )
                .await?;
                print_clean_report(&report);
                cleaned_any = true;
            }

            if let Some(version) = msvc_version {
                let report = msvc_kit::installer::maintenance::clean_installation(
                    &install_dir,
                    &msvc_kit::installer::maintenance::CleanSelection::Component {
                        component: "msvc".to_string(),
                        version: Some(version.clone()),
                    },
                )
                .await?;
                if report.removed == 0
                    && report.already_missing == 0
                    && report.manifests_removed.is_empty()
                {
                    println!("MSVC {version} not found in installed manifests");
                }
                print_clean_report(&report);
                cleaned_any = true;
            }

            if let Some(version) = sdk_version {
                let report = msvc_kit::installer::maintenance::clean_installation(
                    &install_dir,
                    &msvc_kit::installer::maintenance::CleanSelection::Component {
                        component: "sdk".to_string(),
                        version: Some(version.clone()),
                    },
                )
                .await?;
                if report.removed == 0
                    && report.already_missing == 0
                    && report.manifests_removed.is_empty()
                {
                    println!("Windows SDK {version} not found in installed manifests");
                }
                print_clean_report(&report);
                cleaned_any = true;
            }

            if !cleaned_any && !cache {
                println!(
                    "Nothing to clean: pass --all, --msvc-version <v>, --sdk-version <v>, or --cache."
                );
            }

            if cache {
                let cache_dir = install_dir.join("downloads");
                if cache_dir.exists() {
                    tokio::fs::remove_dir_all(&cache_dir).await?;
                    println!("Removed download cache");
                } else {
                    println!("Download cache is already absent");
                }
            }
        }

        Commands::Verify {
            dir,
            install,
            format,
        } => {
            let install_dir = dir.unwrap_or_else(|| config.install_dir.clone());
            let diffs = msvc_kit::installer::maintenance::verify_installation(
                &install_dir,
                install.as_deref(),
            )
            .await?;
            if format == "json" {
                println!("{}", serde_json::to_string_pretty(&diffs)?);
            } else if diffs.is_empty() {
                println!("verified: no differences");
            } else {
                for diff in &diffs {
                    print_installed_diff(diff);
                }
            }
            if !diffs.is_empty() {
                anyhow::bail!("verification found {} difference(s)", diffs.len());
            }
        }

        Commands::Repair { dir, install } => {
            let install_dir = dir.unwrap_or_else(|| config.install_dir.clone());
            let report = msvc_kit::installer::maintenance::repair_installation(
                &install_dir,
                install.as_deref(),
            )
            .await?;
            if report.diffs.is_empty() {
                println!("nothing to repair: installed tree matches its manifest");
            } else {
                println!("found {} difference(s)", report.diffs.len());
                for diff in &report.diffs {
                    print_installed_diff(diff);
                }
                match report.repaired_files {
                    Some(count) => println!("repaired {count} file(s)"),
                    None => println!("installation not modified"),
                }
            }
        }

        Commands::Config {
            set_dir,
            set_msvc,
            set_sdk,
            set_vs_channel,
            reset,
            portable,
            no_portable,
        } => {
            if (portable || no_portable) && config_flag.is_some() {
                anyhow::bail!(
                    "--portable and --no-portable cannot be combined with --config, which always selects the configuration file"
                );
            }

            // Enabling portable mode seeds the portable file with the settings
            // used so far. Disabling it only drops the marker, so neither the
            // portable file nor the per-user configuration is overwritten.
            if portable {
                let persisted = msvc_kit::config::load_persisted_config()?;
                msvc_kit::config::enable_portable_mode().map_err(|e| {
                    anyhow::anyhow!("could not enable portable mode: {e}. The directory holding the msvc-kit executable must be writable.")
                })?;
                msvc_kit::config::save_config(&persisted)?;
                config = persisted;
                println!("Portable mode enabled.\n");
            } else if no_portable {
                let portable_path = msvc_kit::config::get_config_path();
                msvc_kit::config::disable_portable_mode().map_err(|e| {
                    anyhow::anyhow!("could not disable portable mode: {e}. The directory holding the msvc-kit executable must be writable.")
                })?;
                config = msvc_kit::config::load_persisted_config()?;
                println!(
                    "Portable mode disabled; the portable configuration is kept at {}.\n",
                    portable_path.display()
                );
            }

            if reset {
                config = MsvcKitConfig::default();
                save_config(&config)?;
                println!("Configuration reset to defaults");
            } else if set_dir.is_some()
                || set_msvc.is_some()
                || set_sdk.is_some()
                || set_vs_channel.is_some()
            {
                // Persist only stored settings, never an environment override.
                config = msvc_kit::config::load_persisted_config()?;
                if let Some(dir) = set_dir {
                    config.install_dir = dir;
                }
                if let Some(msvc) = set_msvc {
                    config.default_msvc_version = Some(msvc);
                }
                if let Some(sdk) = set_sdk {
                    config.default_sdk_version = Some(sdk);
                }
                if let Some(channel) = set_vs_channel {
                    // Validate eagerly so a typo never reaches the config file.
                    config.default_vs_channel = Some(validate_vs_channel(&channel)?);
                }
                save_config(&config)?;
                println!("Configuration updated");
            }

            println!("Current configuration:\n");
            println!(
                "  Config file: {} ({})",
                msvc_kit::config::get_config_path().display(),
                describe_config_source(config_flag.is_some())
            );
            println!("  Install directory: {}", config.install_dir.display());
            println!(
                "  Cache directory: {}",
                config.effective_cache_dir().display()
            );
            println!(
                "  Default MSVC version: {}",
                config.default_msvc_version.as_deref().unwrap_or("latest")
            );
            println!(
                "  Default SDK version: {}",
                config.default_sdk_version.as_deref().unwrap_or("latest")
            );
            println!(
                "  Default VS channel: {}",
                describe_vs_channel(config.default_vs_channel.as_deref())
            );
            println!("  Default architecture: {}", config.default_arch);
            println!("  Verify hashes: {}", config.verify_hashes);
            println!("  Parallel downloads: {}", config.parallel_downloads);
        }

        Commands::InstallIntoVs { dir, check, auto } => {
            if check {
                // --check mode: enumerate VS instances and their registered MSVC versions
                println!("Checking Visual Studio installations...\n");
                let instances = msvc_kit::install_into_vs::find_vs_instances();
                if instances.is_empty() {
                    println!("No Visual Studio instances with VC Tools found.");
                    println!("\nTroubleshooting:");
                    println!("  - Ensure Visual Studio BuildTools 2022 is installed");
                    println!("  - Ensure the \"VC++ tools\" workload is selected");
                    println!("  - Run from an elevated (admin) prompt if needed");
                } else {
                    for inst in &instances {
                        println!("{} ({})", inst.label, inst.version);
                        println!("   Path: {}", inst.install_path.display());
                        let versions =
                            msvc_kit::install_into_vs::list_vs_msvc_versions(&inst.install_path);
                        if versions.is_empty() {
                            println!("   Registered MSVC: (none)");
                        } else {
                            println!("   Registered MSVC:");
                            for v in &versions {
                                println!("    - {}", v);
                            }
                        }
                        let writable =
                            msvc_kit::install_into_vs::can_write_to_vs(&inst.install_path);
                        println!(
                            "   Writable: {}",
                            if writable {
                                "yes"
                            } else {
                                "no (requires admin)"
                            }
                        );
                        println!();
                    }
                }
            } else if auto {
                // --auto mode: find the latest download in the config install dir
                let install_dir = config.install_dir.clone();
                println!(
                    "Auto-detecting downloaded MSVC toolchain in {}...\n",
                    install_dir.display()
                );
                let msvc_versions = msvc_kit::version::list_installed_msvc(&install_dir);
                if msvc_versions.is_empty() {
                    anyhow::bail!(
                        "No downloaded MSVC toolchain found. Run 'msvc-kit download' first."
                    );
                }
                for v in &msvc_versions {
                    println!(
                        "   Found: {} at {}",
                        v.version,
                        v.install_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default()
                    );
                }
                let latest = &msvc_versions[0];
                let source_dir = latest
                    .install_path
                    .as_ref()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap();
                println!(
                    "\nInstalling latest MSVC {} from {}...\n",
                    latest.version,
                    source_dir.display()
                );

                let instances = msvc_kit::install_into_vs::find_vs_instances();
                if instances.is_empty() {
                    anyhow::bail!("No Visual Studio instance found. Cannot install.");
                }

                let target = &instances[0];
                match msvc_kit::install_into_vs::install_into_vs(source_dir, target) {
                    Ok(result) => {
                        println!(
                            "MSVC {} installed into {} ({})",
                            latest.version,
                            target.label,
                            target.install_path.display()
                        );
                        println!("\nRegistered MSVC toolchains:");
                        for v in &result.registered_versions {
                            println!("  - {}", v);
                        }
                    }
                    Err(e) => {
                        anyhow::bail!("Installation failed: {}\n\nTip: Run from an elevated (admin) command prompt.", e);
                    }
                }
            } else if let Some(ref source_dir) = dir {
                // Explicit directory mode
                println!(
                    "Installing MSVC toolchain from {}...\n",
                    source_dir.display()
                );

                let instances = msvc_kit::install_into_vs::find_vs_instances();
                if instances.is_empty() {
                    anyhow::bail!("No Visual Studio instance found. Cannot install.");
                }

                for (i, inst) in instances.iter().enumerate() {
                    println!(
                        "  [{}.] {} ({})",
                        i + 1,
                        inst.label,
                        inst.install_path.display()
                    );
                }

                let target = &instances[0];
                println!(
                    "\nUsing: {} ({})",
                    target.label,
                    target.install_path.display()
                );

                match msvc_kit::install_into_vs::install_into_vs(source_dir, target) {
                    Ok(result) => {
                        println!("Installation complete!");
                        println!("\nRegistered MSVC toolchains:");
                        for v in &result.registered_versions {
                            println!("  - {}", v);
                        }
                    }
                    Err(e) => {
                        anyhow::bail!("Installation failed: {}\n\nTip: Run from an elevated (admin) command prompt.", e);
                    }
                }
            } else {
                // No flags: show usage
                println!("msvc-kit install-into-vs: Install a downloaded MSVC toolchain into Visual Studio\n");
                println!("Usage:");
                println!("  msvc-kit install-into-vs --check          # Check VS instances and registered versions");
                println!("  msvc-kit install-into-vs --dir <PATH>     # Install from a specific directory");
                println!("  msvc-kit install-into-vs --auto           # Auto-detect and install latest download\n");
                println!("Examples:");
                println!("  msvc-kit install-into-vs --dir C:\\msvc-kit\\14.36");
                println!("  msvc-kit install-into-vs --auto\n");
                println!("This command usually requires administrator privileges.");
            }
        }

        Commands::Bundle {
            output,
            arch,
            host_arch,
            msvc_version,
            sdk_version,
            vs_channel,
            accept_license,
            zip,
        } => {
            if !accept_license {
                println!("License Agreement Required\n");
                println!(
                    "The MSVC compiler and Windows SDK are subject to Microsoft's license terms:"
                );
                println!("  https://visualstudio.microsoft.com/license-terms/\n");
                println!("By using --accept-license, you confirm that you have read and accepted");
                println!("Microsoft's Visual Studio License Terms.\n");
                println!("Usage:");
                println!("  msvc-kit bundle --accept-license [--output <dir>] [--arch <arch>]\n");
                anyhow::bail!(
                    "You must accept the license terms with --accept-license to proceed."
                );
            }

            let arch: Architecture = arch.parse().map_err(|e: String| anyhow::anyhow!(e))?;
            let host_arch: Architecture = host_arch
                .map(|s| s.parse().map_err(|e: String| anyhow::anyhow!(e)))
                .transpose()?
                .unwrap_or_else(Architecture::host);

            println!("msvc-kit - Creating Portable MSVC Bundle\n");
            println!("Output directory: {}", output.display());
            println!("Target architecture: {}", arch);
            println!("Host architecture: {}", host_arch);
            println!(
                "Visual Studio channel: {}",
                describe_vs_channel(resolve_vs_channel(vs_channel.clone(), &config)?.as_deref())
            );
            println!();

            // Create output directory
            tokio::fs::create_dir_all(&output).await?;

            // Download options - download directly to bundle root (not runtime/)
            let options = DownloadOptions {
                msvc_version: msvc_version.clone(),
                sdk_version: sdk_version.clone(),
                target_dir: output.clone(),
                arch,
                host_arch: Some(host_arch),
                verify_hashes: true,
                parallel_downloads: config.parallel_downloads,
                http_client: None,
                progress_handler: None,
                cache_manager: None,
                vs_channel: resolve_vs_channel(vs_channel, &config)?,
                manifest_cache_dir: Some(config.manifest_cache_dir()),
                dry_run: false,
                include_components: Default::default(),
                exclude_patterns: Default::default(),
            };

            // Download and extract MSVC
            println!("Downloading MSVC compiler...");
            let mut msvc_info = download_msvc(&options).await?;
            println!("Extracting MSVC packages...");
            msvc_kit::extract_and_finalize_msvc(&mut msvc_info).await?;
            let msvc_ver = msvc_info.version.clone();
            println!("MSVC {} installed", msvc_ver);

            // Download and extract SDK
            println!("\nDownloading Windows SDK...");
            let sdk_info = download_sdk(&options).await?;
            println!("Extracting SDK packages...");
            msvc_kit::extract_and_finalize_sdk(&sdk_info).await?;
            let sdk_ver = sdk_info.version.clone();
            println!("Windows SDK {} installed", sdk_ver);

            // Create bundle layout
            let layout = BundleLayout::from_root_with_versions(
                &output, &msvc_ver, &sdk_ver, arch, host_arch,
            )?;

            // Generate and save activation scripts (includes README)
            let scripts = generate_bundle_scripts(&layout)?;
            save_bundle_scripts(&layout, &scripts).await?;

            // Copy msvc-kit executable
            let exe_name = if cfg!(windows) {
                "msvc-kit.exe"
            } else {
                "msvc-kit"
            };
            let current_exe = std::env::current_exe()?;
            let target_exe = output.join(exe_name);
            tokio::fs::copy(&current_exe, &target_exe).await?;

            println!("\nBundle created successfully!");
            println!("\nContents:");
            println!("  {}/", output.display());
            println!("  ├── {}", exe_name);
            println!("  ├── setup.bat");
            println!("  ├── setup.ps1");
            println!("  ├── setup.sh");
            println!("  ├── README.txt");
            println!("  ├── VC/Tools/MSVC/{}/", msvc_ver);
            println!("  └── Windows Kits/10/");

            if zip {
                println!("\nCreating zip archive...");
                let zip_name = format!(
                    "msvc-kit-bundle-{}-{}-{}.zip",
                    msvc_ver.replace('.', "_"),
                    sdk_ver.replace('.', "_"),
                    arch
                );
                #[cfg_attr(not(windows), allow(unused_variables))]
                let zip_path = output.parent().unwrap_or(&output).join(&zip_name);

                #[cfg(windows)]
                {
                    let output_str = output.display().to_string();
                    let zip_str = zip_path.display().to_string();
                    let status = std::process::Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-Command",
                            &format!(
                                "Compress-Archive -Path '{}\\*' -DestinationPath '{}' -Force",
                                output_str, zip_str
                            ),
                        ])
                        .status()?;
                    if status.success() {
                        println!("Created: {}", zip_path.display());
                    } else {
                        println!("Failed to create zip archive");
                    }
                }
                #[cfg(not(windows))]
                {
                    println!("Zip creation is only supported on Windows");
                }
            }

            println!("\nDone! Run setup.bat (cmd) or .\\setup.ps1 (PowerShell) to activate.");
        }

        Commands::Query {
            selection,
            component,
            property,
            format,
        } => {
            let request = selection.request(&config)?;
            let component: QueryComponent =
                component.parse().map_err(|e: String| anyhow::anyhow!(e))?;
            let property: QueryProperty =
                property.parse().map_err(|e: String| anyhow::anyhow!(e))?;

            let options = QueryOptions::builder()
                .install_dir(&request.install_dir)
                .arch(request.arch)
                .host_arch(request.host_arch)
                .component(component)
                .property(property);

            let options = if let Some(ref ver) = request.msvc_version {
                options.msvc_version(ver)
            } else {
                options
            };

            let options = if let Some(ref ver) = request.sdk_version {
                options.sdk_version(ver)
            } else {
                options
            };

            let options = options.build();
            let result = query_installation_with_sdk_root(&options, selection.sdk_dir.as_deref())?;

            match format.as_str() {
                "json" => {
                    // JSON output: filter by property
                    let json = match property {
                        QueryProperty::All => serde_json::to_string_pretty(&result.to_json())?,
                        QueryProperty::Path => {
                            let mut paths = serde_json::Map::new();
                            paths.insert(
                                "install_dir".to_string(),
                                serde_json::json!(result.install_dir),
                            );
                            if let Some(ref msvc) = result.msvc {
                                paths.insert(
                                    "msvc_path".to_string(),
                                    serde_json::json!(msvc.install_path),
                                );
                            }
                            if let Some(ref sdk) = result.sdk {
                                paths.insert(
                                    "sdk_path".to_string(),
                                    serde_json::json!(sdk.install_path),
                                );
                            }
                            serde_json::to_string_pretty(&paths)?
                        }
                        QueryProperty::Env => serde_json::to_string_pretty(&result.env_vars)?,
                        QueryProperty::Tools => serde_json::to_string_pretty(&result.tools)?,
                        QueryProperty::Version => {
                            let mut versions = serde_json::Map::new();
                            if let Some(v) = result.msvc_version() {
                                versions.insert(
                                    "msvc".to_string(),
                                    serde_json::Value::String(v.to_string()),
                                );
                            }
                            if let Some(v) = result.sdk_version() {
                                versions.insert(
                                    "sdk".to_string(),
                                    serde_json::Value::String(v.to_string()),
                                );
                            }
                            serde_json::to_string_pretty(&versions)?
                        }
                        QueryProperty::Include => {
                            let paths: Vec<&std::path::PathBuf> = result.all_include_paths();
                            serde_json::to_string_pretty(&paths)?
                        }
                        QueryProperty::Lib => {
                            let paths: Vec<&std::path::PathBuf> = result.all_lib_paths();
                            serde_json::to_string_pretty(&paths)?
                        }
                    };
                    println!("{}", json);
                }
                _ => {
                    // Human-readable text output
                    match property {
                        QueryProperty::All => {
                            print!("{}", result.format_summary());
                            if !result.env_vars.is_empty() {
                                println!("\nEnvironment Variables:");
                                let mut sorted_vars: Vec<_> = result.env_vars.iter().collect();
                                sorted_vars.sort_by_key(|(k, _)| k.as_str());
                                for (key, value) in sorted_vars {
                                    println!("  {}={}", key, value);
                                }
                            }
                        }
                        QueryProperty::Path => {
                            println!("install_dir={}", result.install_dir.display());
                            if let Some(ref msvc) = result.msvc {
                                println!("msvc_path={}", msvc.install_path.display());
                            }
                            if let Some(ref sdk) = result.sdk {
                                println!("sdk_path={}", sdk.install_path.display());
                            }
                        }
                        QueryProperty::Env => {
                            let mut sorted_vars: Vec<_> = result.env_vars.iter().collect();
                            sorted_vars.sort_by_key(|(k, _)| k.as_str());
                            for (key, value) in sorted_vars {
                                println!("{}={}", key, value);
                            }
                        }
                        QueryProperty::Tools => {
                            let mut sorted_tools: Vec<_> = result.tools.iter().collect();
                            sorted_tools.sort_by_key(|(k, _)| k.as_str());
                            for (name, path) in sorted_tools {
                                println!("{}={}", name, path.display());
                            }
                        }
                        QueryProperty::Version => {
                            if let Some(v) = result.msvc_version() {
                                println!("msvc={}", v);
                            }
                            if let Some(v) = result.sdk_version() {
                                println!("sdk={}", v);
                            }
                        }
                        QueryProperty::Include => {
                            for path in result.all_include_paths() {
                                println!("{}", path.display());
                            }
                        }
                        QueryProperty::Lib => {
                            for path in result.all_lib_paths() {
                                println!("{}", path.display());
                            }
                        }
                    }
                }
            }
        }

        Commands::Env { selection, format } => {
            let env = resolve_toolchain_with_sdk_root(
                &selection.request(&config)?,
                selection.sdk_dir.as_deref(),
            )?;
            let vars = get_env_vars(&env);

            match format.as_str() {
                "json" => {
                    println!("{}", serde_json::to_string_pretty(&vars)?);
                }
                _ => {
                    for (key, value) in &vars {
                        println!("{}={}", key, value);
                    }
                }
            }
        }

        Commands::Doctor {
            selection,
            compile,
            format,
        } => {
            let report = doctor_with_sdk_root(
                &DoctorOptions {
                    toolchain: selection.request(&config)?,
                    compile_probe: compile,
                },
                selection.sdk_dir.as_deref(),
            );
            if format == "json" {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.format_summary());
            }
            if !report.is_success() {
                std::process::exit(10);
            }
        }

        Commands::Run { selection, command } => {
            let env = resolve_toolchain_with_sdk_root(
                &selection.request(&config)?,
                selection.sdk_dir.as_deref(),
            )?;
            let status = msvc_kit::execution::run_in_toolchain(&env, &command[0], &command[1..])?;
            std::process::exit(status.code().unwrap_or(1));
        }

        Commands::Lock { selection, output } => {
            let request = selection.request(&config)?;
            let report = doctor_with_sdk_root(
                &DoctorOptions {
                    toolchain: request.clone(),
                    compile_probe: false,
                },
                selection.sdk_dir.as_deref(),
            );
            if !report.is_success() {
                anyhow::bail!(
                    "Cannot lock an incomplete toolchain:\n{}",
                    report.format_summary()
                );
            }
            let lock =
                ToolchainLock::capture_with_sdk_root(&request, selection.sdk_dir.as_deref())?;
            lock.save(&output)?;
            println!(
                "Locked MSVC {} + SDK {} ({}) to {}",
                lock.msvc_version,
                lock.sdk_version,
                lock.fingerprint,
                output.display()
            );
        }

        Commands::Cmake { selection, output } => {
            let env = resolve_toolchain_with_sdk_root(
                &selection.request(&config)?,
                selection.sdk_dir.as_deref(),
            )?;
            msvc_kit::execution::write_cmake_toolchain(&env, &output)?;
            println!("CMake toolchain written to {}", output.display());
        }

        #[cfg(feature = "self-update")]
        Commands::Update { check, version } => {
            let current_version = env!("CARGO_PKG_VERSION");
            let current_exe = std::env::current_exe()
                .map_err(|e| anyhow::anyhow!("Failed to locate current executable: {}", e))?;
            let install_root = infer_self_update_install_root(&current_exe)
                .ok_or_else(|| anyhow::anyhow!("Failed to infer msvc-kit install directory"))?;
            let install_root_str = install_root.to_str().ok_or_else(|| {
                anyhow::anyhow!(
                    "msvc-kit install directory is not valid UTF-8: {}",
                    install_root.display()
                )
            })?;

            // Configure axoupdater with GitHub release source (no cargo-dist receipt needed)
            let source = axoupdater::ReleaseSource {
                release_type: axoupdater::ReleaseSourceType::GitHub,
                owner: "loonghao".to_string(),
                name: "msvc-kit".to_string(),
                app_name: "msvc-kit".to_string(),
            };

            let mut updater = axoupdater::AxoUpdater::new_for("msvc-kit");
            updater.set_release_source(source);
            updater.set_install_dir(install_root_str);
            updater
                .set_current_version(
                    current_version
                        .parse()
                        .map_err(|e| anyhow::anyhow!("Failed to parse current version: {}", e))?,
                )
                .map_err(|e| anyhow::anyhow!("{}", e))?;

            // Disable installer output noise
            updater.disable_installer_output();

            // Use GitHub token from environment if available to avoid 403 rate limiting
            if let Ok(token) = std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN"))
            {
                if !token.is_empty() {
                    updater.set_github_token(&token);
                }
            }

            if let Some(ref target_version) = version {
                updater.configure_version_specifier(axoupdater::UpdateRequest::SpecificVersion(
                    target_version.clone(),
                ));
                updater.always_update(true);
            }

            if check {
                println!("Checking for updates...\n");
                println!("Current version: v{}", current_version);

                match updater.query_new_version().await {
                    Ok(Some(new_version)) => {
                        println!("Latest version:  v{}", new_version);
                        println!("\nA new version is available!");
                        println!("Run 'msvc-kit update' to upgrade.");
                    }
                    Ok(None) => {
                        println!("\nYou are running the latest version.");
                    }
                    Err(e) => {
                        let err_msg = format!("{}", e);
                        println!("Failed to check for updates: {}", err_msg);
                        if err_msg.contains("403") || err_msg.contains("rate") {
                            println!("\nHint: GitHub API rate limit may have been reached.");
                            println!("Set GITHUB_TOKEN or GH_TOKEN environment variable to authenticate.");
                        }
                    }
                }
            } else {
                println!("Updating msvc-kit...\n");
                println!("Current version: v{}", current_version);

                match updater.run().await {
                    Ok(Some(result)) => {
                        let verified_exe = verify_updated_executable(
                            &current_exe,
                            result.install_prefix.as_std_path(),
                            &result.new_version.to_string(),
                        )
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Update installer completed, but the installed executable could not be verified: {}",
                                e
                            )
                        })?;
                        println!("\nUpdated to v{}!", result.new_version);
                        println!("Verified executable: {}", verified_exe.display());
                        println!("Please restart msvc-kit to use the new version.");
                    }
                    Ok(None) => {
                        println!(
                            "\nAlready running the latest version (v{}).",
                            current_version
                        );
                    }
                    Err(e) => {
                        let err_msg = format!("{}", e);
                        let mut hint = String::new();
                        if err_msg.contains("403") || err_msg.contains("rate") {
                            hint = "\nHint: GitHub API rate limit may have been reached. Set GITHUB_TOKEN or GH_TOKEN environment variable to authenticate."
                                .to_string();
                        }
                        anyhow::bail!("Failed to update: {}{}", e, hint);
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        // Catches duplicate short/long flags across global and subcommand args.
        Cli::command().debug_assert();
    }

    #[test]
    fn infer_self_update_install_root_strips_bin_directory() {
        let root_dir = PathBuf::from("msvc-kit");
        let exe = root_dir.join("bin").join("msvc-kit");

        let root = infer_self_update_install_root(&exe).unwrap();

        assert_eq!(root, root_dir);
    }

    #[test]
    fn infer_self_update_install_root_uses_parent_for_non_bin_directory() {
        let root_dir = PathBuf::from("tools");
        let exe = root_dir.join("msvc-kit");

        let root = infer_self_update_install_root(&exe).unwrap();

        assert_eq!(root, root_dir);
    }

    #[test]
    fn updated_executable_candidates_include_legacy_and_cargo_dist_layouts() {
        let root = PathBuf::from("tools");
        let exe = root.join("msvc-kit");

        let candidates = updated_executable_candidates(&exe, &root);

        assert_eq!(
            candidates,
            vec![root.join("msvc-kit"), root.join("bin").join("msvc-kit"),]
        );
    }

    #[test]
    fn parse_msvc_kit_version_accepts_exact_version_output() {
        assert_eq!(parse_msvc_kit_version("msvc-kit 0.2.13"), Some("0.2.13"));
    }

    #[test]
    fn parse_msvc_kit_version_rejects_unexpected_output() {
        assert_eq!(parse_msvc_kit_version("msvc-kit version 0.2.13"), None);
        assert_eq!(parse_msvc_kit_version("0.2.13"), None);
    }

    #[test]
    fn verify_updated_executable_reports_missing_candidates() {
        let temp = tempfile::tempdir().expect("temp dir");
        let exe = temp.path().join("bin").join("msvc-kit.exe");

        let err = verify_updated_executable(&exe, temp.path(), "9.9.9").unwrap_err();

        assert!(err.contains("updated executable verification failed"));
        assert!(err.contains("does not exist"));
    }
}
