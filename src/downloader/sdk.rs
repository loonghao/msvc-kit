//! Windows SDK download functionality

use async_trait::async_trait;

use super::http::create_http_client;
use super::traits::{ComponentDownloader, ComponentType};
use super::{
    common::CommonDownloader, DownloadOptions, DownloadPreview, PackagePreview, VsManifest,
};
use crate::error::{MsvcKitError, Result};
use crate::installer::InstallInfo;
use crate::version::Architecture;

fn select_sdk_version(manifest: &VsManifest, requested: Option<&str>) -> Result<String> {
    let version = match requested {
        Some(requested) => manifest.resolve_sdk_version(requested),
        None => manifest.get_latest_sdk_version(),
    };
    version.ok_or_else(|| {
        MsvcKitError::VersionNotFound(format!(
            "Windows SDK selector {:?} not found. Available: {:?}",
            requested,
            manifest.list_sdk_versions()
        ))
    })
}

fn sdk_packages(
    manifest: &VsManifest,
    version: &str,
    target: &str,
    host: &str,
) -> Vec<super::Package> {
    let mut packages = manifest.find_sdk_packages(version, target);
    if target != host {
        for package in manifest.find_sdk_packages(version, host) {
            if !packages.iter().any(|existing| existing.id == package.id) {
                packages.push(package);
            }
        }
    }
    packages
}

/// Windows SDK downloader
pub struct SdkDownloader {
    downloader: CommonDownloader,
}

impl SdkDownloader {
    /// Create a new SDK downloader
    pub fn new(options: DownloadOptions) -> Self {
        let client = options
            .http_client
            .clone()
            .unwrap_or_else(create_http_client);
        let progress_handler = options.progress_handler.clone();
        let cache_manager = options.cache_manager.clone();

        let mut downloader = CommonDownloader::with_client(options, client);
        if let Some(handler) = progress_handler {
            downloader = downloader.with_progress_handler(handler);
        }
        if let Some(cm) = cache_manager {
            downloader = downloader.with_cache_manager(cm);
        }

        Self { downloader }
    }

    /// Preview what would be downloaded (dry-run mode)
    pub async fn preview(&self) -> Result<DownloadPreview> {
        let cache_dir = self.downloader.configured_manifest_cache_dir();
        let selection = self.downloader.options.vs_channel_selection()?;
        let (manifest, channel) = VsManifest::fetch_with_selection(selection, &cache_dir).await?;
        tracing::debug!("Using {} for package discovery", channel);

        let version =
            select_sdk_version(&manifest, self.downloader.options.sdk_version.as_deref())?;

        let target_arch = self.downloader.options.arch.to_string();
        let host_arch = self
            .downloader
            .options
            .host_arch
            .unwrap_or(Architecture::host())
            .to_string();
        let packages = sdk_packages(&manifest, &version, &target_arch, &host_arch);

        let file_count: usize = packages.iter().map(|p| p.payloads.len()).sum();
        let total_size: u64 = packages.iter().map(|p| p.total_size).sum();

        let package_previews: Vec<PackagePreview> = packages
            .iter()
            .map(|p| PackagePreview {
                id: p.id.clone(),
                version: p.version.clone(),
                file_count: p.payloads.len(),
                size: p.total_size,
            })
            .collect();

        Ok(DownloadPreview {
            component: "Windows SDK".to_string(),
            version,
            package_count: packages.len(),
            file_count,
            total_size,
            packages: package_previews,
        })
    }

    /// Internal download implementation
    async fn download_impl_with_digests(
        &self,
    ) -> Result<(
        InstallInfo,
        std::collections::HashMap<std::path::PathBuf, String>,
    )> {
        // Check for dry-run mode
        if self.downloader.options.dry_run {
            let preview = self.preview().await?;
            tracing::info!("Dry-run mode: {}", preview.format());
            for pkg in &preview.packages {
                tracing::info!(
                    "  - {} v{} ({} files, {})",
                    pkg.id,
                    pkg.version,
                    pkg.file_count,
                    humansize::format_size(pkg.size, humansize::BINARY)
                );
            }
            return Ok((
                InstallInfo {
                    component_type: "sdk".to_string(),
                    version: preview.version,
                    install_path: self.downloader.options.target_dir.clone(),
                    downloaded_files: vec![],
                    arch: self.downloader.options.arch,
                },
                std::collections::HashMap::new(),
            ));
        }

        // Use custom cache dir if a cache_manager was injected
        let cache_dir = self.downloader.manifest_cache_dir();
        let selection = self.downloader.options.vs_channel_selection()?;
        let (manifest, channel) = VsManifest::fetch_with_selection(selection, &cache_dir).await?;
        tracing::info!("Using {} for package discovery", channel);

        // List available versions for debugging
        let available_versions = manifest.list_sdk_versions();
        tracing::debug!("Available SDK versions: {:?}", available_versions);

        // Determine version to download
        let version =
            select_sdk_version(&manifest, self.downloader.options.sdk_version.as_deref())?;

        tracing::info!("Selected Windows SDK version: {}", version);

        // Determine target architecture
        let target_arch = self.downloader.options.arch.to_string();

        tracing::info!("Target architecture: {}", target_arch);

        // Find packages to download
        let host_arch = self
            .downloader
            .options
            .host_arch
            .unwrap_or(Architecture::host())
            .to_string();
        let packages = sdk_packages(&manifest, &version, &target_arch, &host_arch);

        if packages.is_empty() {
            return Err(MsvcKitError::ComponentNotFound(format!(
                "No Windows SDK packages found for version {} (target: {})",
                version, target_arch
            )));
        }

        tracing::info!("Found {} SDK packages to download", packages.len());
        for pkg in &packages {
            tracing::debug!(
                "  - {} ({})",
                pkg.id,
                humansize::format_size(pkg.total_size, humansize::BINARY)
            );
        }

        // Create download directory with version and architecture info
        // Structure: downloads/sdk/{build_number}_{target}/
        // Extract build number from version (e.g., "10.0.26100.0" -> "26100")
        let build_number = version.split('.').nth(2).unwrap_or(&version);
        let download_subdir = format!("{}_{}", build_number, target_arch.to_lowercase());
        let download_dir = self
            .downloader
            .options
            .target_dir
            .join("downloads")
            .join("sdk")
            .join(&download_subdir);
        tokio::fs::create_dir_all(&download_dir).await?;

        tracing::info!(
            "Download directory: {:?} (version={}, target={})",
            download_dir,
            version,
            target_arch
        );

        // Download all packages
        let (downloaded_files, digests) = self
            .downloader
            .download_packages_with_digests(&packages, &download_dir, "Windows SDK")
            .await?;

        tracing::info!("Downloaded {} SDK packages", downloaded_files.len());

        // Return InstallInfo with target_dir as install_path (not extracted yet)
        Ok((
            InstallInfo {
                component_type: "sdk".to_string(),
                version,
                install_path: self.downloader.options.target_dir.clone(),
                downloaded_files,
                arch: self.downloader.options.arch,
            },
            digests,
        ))
    }

    /// Download Windows SDK components
    pub async fn download(&self) -> Result<InstallInfo> {
        Ok(self.download_impl_with_digests().await?.0)
    }

    /// Download SDK components and return verified payload digests (internal).
    #[doc(hidden)]
    pub async fn download_with_digests(
        &self,
    ) -> Result<(
        InstallInfo,
        std::collections::HashMap<std::path::PathBuf, String>,
    )> {
        self.download_impl_with_digests().await
    }
}

#[async_trait]
impl ComponentDownloader for SdkDownloader {
    async fn download(&self) -> Result<InstallInfo> {
        self.download().await
    }

    fn component_type(&self) -> ComponentType {
        ComponentType::Sdk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::traits::FileSystemCacheManager;
    use std::sync::Arc;

    #[test]
    fn sdk_downloader_new_without_cache_manager() {
        let options = DownloadOptions::default();
        let downloader = SdkDownloader::new(options);
        // cache_manager should be None when not set
        assert!(downloader.downloader.cache_manager.is_none());
    }

    #[test]
    fn sdk_downloader_new_with_cache_manager() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_mgr = Arc::new(FileSystemCacheManager::new(temp_dir.path()));

        let options = DownloadOptions::builder()
            .cache_manager(cache_mgr.clone())
            .build();

        let downloader = SdkDownloader::new(options);
        // cache_manager should be Some when set via options
        assert!(downloader.downloader.cache_manager.is_some());
        // Verify manifest_cache_dir uses the injected cache manager
        let cache_dir = downloader.downloader.manifest_cache_dir();
        assert_eq!(cache_dir, temp_dir.path().join("manifests"));
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use crate::downloader::manifest::VsPackage;
    use std::collections::HashMap;

    fn manifest() -> VsManifest {
        let packages = [
            "Win11SDK_10.0.26100_x64",
            "Win11SDK_10.0.26100_arm64",
            "Win11SDK_10.0.26100_neutral",
        ]
        .into_iter()
        .map(|id| VsPackage {
            id: id.into(),
            version: "10.0.26100.0".into(),
            package_type: "MSI".into(),
            chip: None,
            language: None,
            payloads: vec![],
            dependencies: HashMap::new(),
            machine_arch: None,
            product_arch: None,
        })
        .collect();
        VsManifest {
            manifest_version: "1".into(),
            engine_version: None,
            packages,
        }
    }

    #[test]
    fn cross_sdk_selection_includes_host_tools_and_target_components_once() {
        let selected = sdk_packages(&manifest(), "10.0.26100.0", "arm64", "x64");
        assert_eq!(selected.len(), 3);
        assert!(selected.iter().any(|package| package.id.ends_with("_x64")));
        assert!(selected
            .iter()
            .any(|package| package.id.ends_with("_arm64")));
        assert_eq!(
            selected
                .iter()
                .filter(|package| package.id.ends_with("_neutral"))
                .count(),
            1
        );
    }

    #[test]
    fn sdk_selectors_require_complete_version_components() {
        assert_eq!(
            select_sdk_version(&manifest(), Some("26100")).unwrap(),
            "10.0.26100.0"
        );
        assert!(select_sdk_version(&manifest(), Some("6100")).is_err());
        assert!(select_sdk_version(&manifest(), Some("10.0.26")).is_err());
    }
}
