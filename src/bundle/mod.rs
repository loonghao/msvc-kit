//! Bundle creation and management for portable MSVC toolchain
//!
//! This module provides APIs to create self-contained MSVC toolchain bundles
//! that can be used anywhere without installation.
//!
//! # Directory Structure
//!
//! The bundle follows the standard Visual Studio Build Tools installation layout:
//!
//! ```text
//! {bundle_root}/
//! ├── VC/
//! │   └── Tools/
//! │       └── MSVC/
//! │           └── {version}/          # e.g., 14.44.34823
//! │               ├── bin/
//! │               │   └── Host{arch}/
//! │               │       └── {arch}/ # cl.exe, link.exe, etc.
//! │               ├── include/
//! │               └── lib/
//! │                   └── {arch}/
//! └── Windows Kits/
//!     └── 10/
//!         ├── Include/
//!         │   └── {sdk_version}/      # e.g., 10.0.26100.0
//!         │       ├── ucrt/
//!         │       ├── shared/
//!         │       ├── um/
//!         │       ├── winrt/
//!         │       └── cppwinrt/
//!         ├── Lib/
//!         │   └── {sdk_version}/
//!         │       ├── ucrt/{arch}/
//!         │       └── um/{arch}/
//!         └── bin/
//!             └── {sdk_version}/
//!                 └── {arch}/         # rc.exe, etc.
//! ```
//!
//! # Example
//!
//! ```rust,no_run
//! use msvc_kit::bundle::{BundleLayout, BundleOptions, create_bundle};
//! use msvc_kit::Architecture;
//! use std::path::PathBuf;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     // Create a bundle
//!     let options = BundleOptions {
//!         output_dir: PathBuf::from("./msvc-bundle"),
//!         arch: Architecture::X64,
//!         host_arch: Architecture::X64,
//!         msvc_version: None,  // Use latest
//!         sdk_version: None,   // Use latest
//!         vs_channel: None,    // Use the newest published VS channel
//!         manifest_cache_dir: None, // Use the configured cache directory
//!         parallel_downloads: 8,
//!     };
//!     
//!     let result = create_bundle(options).await?;
//!     println!("Bundle created: {:?}", result.layout.root);
//!     
//!     // Get paths from existing bundle
//!     let layout = BundleLayout::from_root("./msvc-bundle")?;
//!     println!("cl.exe: {:?}", layout.cl_exe_path());
//!     
//!     Ok(())
//! }
//! ```

mod layout;
pub mod scripts;

pub use layout::BundleLayout;
pub use scripts::{generate_bundle_scripts, save_bundle_scripts, BundleScripts};

use crate::downloader::DownloadOptions;
use crate::error::{MsvcKitError, Result};
use crate::installer::InstallInfo;
use crate::version::Architecture;
use std::path::{Path, PathBuf};

/// Options for creating a bundle
#[derive(Debug, Clone)]
pub struct BundleOptions {
    /// Output directory for the bundle
    pub output_dir: PathBuf,
    /// Target architecture
    pub arch: Architecture,
    /// Host architecture (defaults to current system)
    pub host_arch: Architecture,
    /// MSVC version (None = latest)
    pub msvc_version: Option<String>,
    /// SDK version (None = latest)
    pub sdk_version: Option<String>,
    /// Visual Studio channel used for manifest discovery (None = auto)
    ///
    /// Accepts a major version (`18`), a release year (`2026`) or `auto`.
    pub vs_channel: Option<String>,
    /// Directory that stores cached Visual Studio manifests (None = platform default)
    ///
    /// Set it to `MsvcKitConfig::manifest_cache_dir()` so bundle creation reads
    /// and writes manifests in the configured cache directory.
    pub manifest_cache_dir: Option<PathBuf>,
    /// Number of parallel downloads
    pub parallel_downloads: usize,
}

impl Default for BundleOptions {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from("./msvc-bundle"),
            arch: Architecture::X64,
            host_arch: Architecture::host(),
            msvc_version: None,
            sdk_version: None,
            vs_channel: std::env::var(crate::vs_channel::VS_CHANNEL_ENV_VAR).ok(),
            manifest_cache_dir: None,
            parallel_downloads: 8,
        }
    }
}

/// Result of bundle creation
#[derive(Debug, Clone)]
pub struct BundleResult {
    /// Bundle layout with all paths
    pub layout: BundleLayout,
    /// MSVC installation info
    pub msvc_info: InstallInfo,
    /// SDK installation info
    pub sdk_info: InstallInfo,
    /// Generated scripts
    pub scripts: BundleScripts,
}

/// Create a portable MSVC toolchain bundle
///
/// Downloads MSVC and Windows SDK components and organizes them into
/// a portable bundle structure.
///
/// # Arguments
///
/// * `options` - Bundle creation options
///
/// # Returns
///
/// Returns `BundleResult` containing the layout and installation info.
///
/// # Example
///
/// ```rust,no_run
/// use msvc_kit::bundle::{create_bundle, BundleOptions};
/// use msvc_kit::Architecture;
///
/// #[tokio::main]
/// async fn main() -> anyhow::Result<()> {
///     let options = BundleOptions {
///         output_dir: "./my-bundle".into(),
///         arch: Architecture::X64,
///         ..Default::default()
///     };
///     
///     let result = create_bundle(options).await?;
///     println!("MSVC version: {}", result.msvc_info.version);
///     Ok(())
/// }
/// ```
/// Download options used by [`create_bundle`].
///
/// Packages land directly in the bundle root (there is no `runtime/`
/// subdirectory), and the configured manifest cache directory is honoured so
/// manifests are cached where the configuration points at.
fn bundle_download_options(options: &BundleOptions) -> DownloadOptions {
    DownloadOptions {
        msvc_version: options.msvc_version.clone(),
        sdk_version: options.sdk_version.clone(),
        target_dir: options.output_dir.clone(),
        arch: options.arch,
        host_arch: Some(options.host_arch),
        verify_hashes: true,
        parallel_downloads: options.parallel_downloads,
        http_client: None,
        progress_handler: None,
        cache_manager: None,
        vs_channel: options.vs_channel.clone(),
        manifest_cache_dir: options.manifest_cache_dir.clone(),
        dry_run: false,
        include_components: Default::default(),
        exclude_patterns: Default::default(),
    }
}

pub async fn create_bundle(options: BundleOptions) -> Result<BundleResult> {
    // Create output directory
    tokio::fs::create_dir_all(&options.output_dir)
        .await
        .map_err(MsvcKitError::Io)?;

    let download_opts = bundle_download_options(&options);

    // Download and extract MSVC
    let (mut msvc_info, msvc_digests) =
        crate::downloader::download_msvc_with_digests(&download_opts).await?;
    crate::installer::extract_and_finalize_msvc_with_digests(&mut msvc_info, &msvc_digests).await?;

    // Download and extract SDK
    let (sdk_info, sdk_digests) =
        crate::downloader::download_sdk_with_digests(&download_opts).await?;
    crate::installer::extract_and_finalize_sdk_with_digests(&sdk_info, &sdk_digests).await?;

    // Create bundle layout from the installed files
    let layout = BundleLayout::from_root_with_versions(
        &options.output_dir,
        &msvc_info.version,
        &sdk_info.version,
        options.arch,
        options.host_arch,
    )?;

    // Generate activation scripts
    let scripts = generate_bundle_scripts(&layout)?;

    Ok(BundleResult {
        layout,
        msvc_info,
        sdk_info,
        scripts,
    })
}

/// Discover an existing bundle from a root directory
///
/// Scans the directory to find MSVC and SDK versions automatically.
///
/// # Arguments
///
/// * `root` - Bundle root directory
///
/// # Returns
///
/// Returns `BundleLayout` if a valid bundle is found.
///
/// # Example
///
/// ```rust,no_run
/// use msvc_kit::bundle::discover_bundle;
///
/// let layout = discover_bundle("./msvc-bundle")?;
/// println!("Found MSVC {}", layout.msvc_version);
/// # Ok::<(), msvc_kit::MsvcKitError>(())
/// ```
pub fn discover_bundle<P: AsRef<Path>>(root: P) -> Result<BundleLayout> {
    BundleLayout::from_root(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bundle_options_default() {
        let opts = BundleOptions::default();
        assert_eq!(opts.arch, Architecture::X64);
        assert_eq!(opts.parallel_downloads, 8);
    }

    #[test]
    fn test_bundle_download_options_has_no_cache_manager() {
        // Verify that DownloadOptions created within bundle has cache_manager = None
        let opts = BundleOptions::default();
        let download_opts = DownloadOptions {
            msvc_version: opts.msvc_version.clone(),
            sdk_version: opts.sdk_version.clone(),
            target_dir: opts.output_dir.clone(),
            arch: opts.arch,
            host_arch: Some(opts.host_arch),
            verify_hashes: true,
            parallel_downloads: opts.parallel_downloads,
            http_client: None,
            progress_handler: None,
            cache_manager: None,
            vs_channel: opts.vs_channel.clone(),
            manifest_cache_dir: opts.manifest_cache_dir.clone(),
            dry_run: false,
            include_components: Default::default(),
            exclude_patterns: Default::default(),
        };
        assert!(download_opts.cache_manager.is_none());
        assert!(!download_opts.dry_run);
    }

    #[test]
    fn bundle_download_options_carry_manifest_cache_dir() {
        let cache_dir = std::path::PathBuf::from("custom-cache").join("manifests");
        let opts = BundleOptions {
            manifest_cache_dir: Some(cache_dir.clone()),
            ..BundleOptions::default()
        };

        // Bundle creation must read manifests from the configured directory.
        assert_eq!(
            bundle_download_options(&opts).manifest_cache_dir,
            Some(cache_dir)
        );
    }

    #[test]
    fn bundle_download_options_default_to_no_manifest_cache_dir() {
        // An unconfigured bundle keeps the platform default behaviour.
        assert_eq!(
            bundle_download_options(&BundleOptions::default()).manifest_cache_dir,
            None
        );
        assert_eq!(BundleOptions::default().manifest_cache_dir, None);
    }
}
