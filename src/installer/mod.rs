//! Installation and extraction functionality

pub mod cas;
mod contracts;
pub mod detection;
mod extractor;
pub mod lock_v2;
pub mod maintenance;
pub mod msi;
#[cfg(any(windows, test))]
mod msi_stage;
mod path_safety;
pub mod plan;
pub mod provider;
pub mod pruning;
pub mod resolver;
pub(crate) mod secure_fs;
pub mod transaction;

pub use plan::{
    apply_install_plan, apply_install_plan_with_cache, create_install_plan,
    create_install_plan_with_profile, load_and_verify_plan, revalidate_plan,
    verify_downloaded_against_plan, ApplyReport, DiskUsageEstimate, InstallPlanDocument,
    PlanAction, PlanActionKind, PlanOptions, PlanPayload, PlanRequest, PlanRevalidation,
    PrivilegeRequirement, ResolvedSummary,
};

use futures::{stream, StreamExt};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::constants::{extraction as ext_const, progress as progress_const};
use crate::error::Result;
use crate::version::Architecture;
use secure_fs::SecureRoot;

pub use contracts::{InstalledFileEntry, InstalledManifest, INSTALLED_MANIFEST_SCHEMA};
pub use extractor::{extract_cab, extract_msi, extract_vsix, get_extractor};
use extractor::{
    extract_cab_with_progress, extract_msi_with_progress, extract_vsix_with_progress,
    inner_progress_enabled,
};

const SDK_OPTIONAL_MSI_SKIP_PATTERNS: &[&str] = &["application verifier", "winrt intellisense"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SdkExtractionAction {
    Extract,
    KeepSourceMedia,
    SkipOptional,
    SkipUnsupported,
}

pub(crate) fn classify_sdk_payload_for_extraction(file: &Path) -> SdkExtractionAction {
    let extension = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match extension.as_str() {
        "msi" => {
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_lowercase();
            if SDK_OPTIONAL_MSI_SKIP_PATTERNS
                .iter()
                .any(|pattern| name.contains(pattern))
            {
                SdkExtractionAction::SkipOptional
            } else {
                SdkExtractionAction::Extract
            }
        }
        "cab" => SdkExtractionAction::KeepSourceMedia,
        _ => SdkExtractionAction::SkipUnsupported,
    }
}

fn sdk_payloads_to_extract(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut extractable = Vec::new();
    let mut source_media = 0usize;
    let mut optional = 0usize;
    let mut unsupported = 0usize;

    for file in files {
        match classify_sdk_payload_for_extraction(file) {
            SdkExtractionAction::Extract => extractable.push(file.clone()),
            SdkExtractionAction::KeepSourceMedia => source_media += 1,
            SdkExtractionAction::SkipOptional => {
                optional += 1;
                tracing::info!(
                    "Skipping optional Windows SDK MSI that is not required for MSVC toolchains: {:?}",
                    file
                );
            }
            SdkExtractionAction::SkipUnsupported => unsupported += 1,
        }
    }

    tracing::info!(
        "Windows SDK extraction plan: {} MSI files, {} source CAB files retained, {} optional MSI files skipped, {} unsupported payloads skipped",
        extractable.len(),
        source_media,
        optional,
        unsupported
    );

    extractable
}

/// Extract a package based on its file extension
pub async fn extract_package(file: &Path, target_dir: &Path) -> Result<()> {
    extract_package_with_progress(file, target_dir, inner_progress_enabled()).await
}

async fn extract_package_with_progress(
    file: &Path,
    target_dir: &Path,
    show_progress: bool,
) -> Result<()> {
    let extension = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match extension.as_str() {
        "vsix" | "zip" => extract_vsix_with_progress(file, target_dir, show_progress).await,
        "msi" => extract_msi_with_progress(file, target_dir, show_progress).await,
        "cab" => extract_cab_with_progress(file, target_dir, show_progress).await,
        _ => {
            tracing::warn!("Unknown file type: {:?}, skipping extraction", file);
            Ok(())
        }
    }
}

/// Extract a package into an already-opened secure staging anchor.
///
/// VSIX/ZIP and CAB extraction perform every write relative to the anchor's
/// directory handle, so a reparse point substituted under the staging root
/// cannot redirect extracted files. MSI administrative extraction is delegated
/// to the Windows Installer engine, which writes by path; the staged tree is
/// still enumerated and hashed through the secure root afterwards, so a
/// misdirected extraction cannot reach the commit path (see the audit
/// document's known limitations).
async fn extract_package_secure(
    anchor: &SecureRoot,
    file: &Path,
    show_progress: bool,
    expected_sha256: Option<&str>,
) -> Result<()> {
    let extension = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match extension.as_str() {
        "vsix" | "zip" => extractor::extract_vsix_sync_into(anchor, file, show_progress),
        "cab" => extractor::extract_cab_sync_into(anchor, file, show_progress),
        "msi" => {
            extractor::extract_msi_with_progress_and_digest(
                file,
                anchor.path(),
                show_progress,
                expected_sha256,
            )
            .await
        }
        _ => {
            tracing::warn!("Unknown file type: {:?}, skipping extraction", file);
            Ok(())
        }
    }
}

async fn extraction_marker_path(marker_dir: &Path, file: &Path) -> PathBuf {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let metadata = tokio::fs::metadata(file).await.ok();
    let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified = metadata
        .and_then(|m| m.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);

    let mut hasher = Sha256::new();
    hasher.update(file.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(size.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(modified.to_le_bytes());
    let fingerprint = hex::encode(hasher.finalize());

    marker_dir.join(format!("{}-{}.done", name, &fingerprint[..16]))
}

/// Extract multiple packages with a unified progress bar (parallel extraction)
pub async fn extract_packages_with_progress(
    files: &[PathBuf],
    target_dir: &Path,
    label: &str,
) -> Result<()> {
    let total = files.len() as u64;
    let pb = ProgressBar::new_spinner();
    pb.set_draw_target(ProgressDrawTarget::stderr_with_hz(4));
    pb.set_style(
        ProgressStyle::with_template("{spinner:.green} [{elapsed_precise}] {msg}")
            .unwrap()
            .tick_chars("⠁⠃⠇⠋⠙⠸⠴⠦"),
    );
    pb.enable_steady_tick(Duration::from_millis(progress_const::PROGRESS_TICK_MS));
    pb.set_message(format!("{} extracting 0/{} files", label, total));

    // cache marker dir
    let marker_dir = target_dir.join(".msvc-kit-extracted");
    tokio::fs::create_dir_all(&marker_dir).await.ok();

    // Determine parallel extraction count (use CPU cores, capped by constant)
    let num_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let parallel_count = num_cpus.min(ext_const::DEFAULT_PARALLEL_EXTRACTIONS);

    // Counters for progress tracking
    let extracted_count = Arc::new(AtomicUsize::new(0));
    let skipped_count = Arc::new(AtomicUsize::new(0));

    // Filter files that need extraction (not cached)
    let mut files_to_extract = Vec::new();
    let mut cached_files = Vec::new();

    for file in files.iter() {
        let marker = extraction_marker_path(&marker_dir, file).await;

        if marker.exists() {
            cached_files.push(file.clone());
        } else {
            files_to_extract.push(file.clone());
        }
    }

    // Update progress for cached files
    let cached_count = cached_files.len();
    if cached_count > 0 {
        skipped_count.fetch_add(cached_count, Ordering::Relaxed);
        pb.set_message(format!(
            "{} extracting {}/{} (skipped {} cached)",
            label,
            0,
            files_to_extract.len(),
            cached_count
        ));
    }

    // Extract files in parallel
    let target_dir = target_dir.to_path_buf();
    let label = label.to_string();
    let pb = Arc::new(pb);

    let results: Vec<Result<PathBuf>> = stream::iter(files_to_extract)
        .map(|file| {
            let target_dir = target_dir.clone();
            let marker_dir = marker_dir.clone();
            let extracted_count = extracted_count.clone();
            let skipped_count = skipped_count.clone();
            let pb = pb.clone();
            let label = label.clone();
            let total = total as usize;

            async move {
                let marker = extraction_marker_path(&marker_dir, &file).await;

                // Extract the package
                extract_package_with_progress(&file, &target_dir, false).await?;

                // Mark as extracted
                let _ = tokio::fs::write(&marker, b"ok").await;

                // Update progress
                let done = extracted_count.fetch_add(1, Ordering::Relaxed) + 1;
                let skip = skipped_count.load(Ordering::Relaxed);
                pb.set_message(format!(
                    "{} extracting {}/{} (done {}, cached {})",
                    label,
                    done + skip,
                    total,
                    done,
                    skip
                ));

                Ok(file)
            }
        })
        .buffer_unordered(parallel_count)
        .collect()
        .await;

    // Check for errors
    for result in results {
        result?;
    }

    let final_extracted = extracted_count.load(Ordering::Relaxed);
    let final_skipped = skipped_count.load(Ordering::Relaxed);
    pb.finish_with_message(format!(
        "{} extraction done ({} extracted, {} cached)",
        label, final_extracted, final_skipped
    ));
    Ok(())
}

/// Information about an installed component
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallInfo {
    /// Component type (msvc, sdk)
    pub component_type: String,

    /// Installed version
    pub version: String,

    /// Installation path
    pub install_path: PathBuf,

    /// List of downloaded files
    pub downloaded_files: Vec<PathBuf>,

    /// Target architecture
    pub arch: Architecture,
}

impl InstallInfo {
    /// Check if the installation is valid
    pub fn is_valid(&self) -> bool {
        self.install_path.exists()
    }

    /// Get the total size of downloaded files
    pub fn total_size(&self) -> u64 {
        self.downloaded_files
            .iter()
            .filter_map(|p| p.metadata().ok())
            .map(|m| m.len())
            .sum()
    }

    /// Get the bin directory for this component
    pub fn bin_dir(&self) -> PathBuf {
        match self.component_type.as_str() {
            "msvc" => {
                let host_dir = self.arch.msvc_host_dir();
                let target_dir = self.arch.msvc_target_dir();
                self.install_path
                    .join("bin")
                    .join(host_dir)
                    .join(target_dir)
            }
            "sdk" => self
                .install_path
                .join("bin")
                .join(&self.version)
                .join(self.arch.to_string()),
            _ => self.install_path.join("bin"),
        }
    }

    /// Get the include directory for this component
    pub fn include_dir(&self) -> PathBuf {
        match self.component_type.as_str() {
            "msvc" => self.install_path.join("include"),
            "sdk" => self.install_path.join("Include").join(&self.version),
            _ => self.install_path.join("include"),
        }
    }

    /// Get the lib directory for this component
    pub fn lib_dir(&self) -> PathBuf {
        match self.component_type.as_str() {
            "msvc" => self.install_path.join("lib").join(self.arch.to_string()),
            "sdk" => self
                .install_path
                .join("Lib")
                .join(&self.version)
                .join("um")
                .join(self.arch.to_string()),
            _ => self.install_path.join("lib"),
        }
    }

    /// Export install info to JSON
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "component_type": self.component_type,
            "version": self.version,
            "install_path": self.install_path,
            "bin_dir": self.bin_dir(),
            "include_dir": self.include_dir(),
            "lib_dir": self.lib_dir(),
            "arch": self.arch.to_string(),
            "is_valid": self.is_valid(),
            "total_size": self.total_size(),
        })
    }
}

/// Validate the downloader-provided digest map against the plan-pinned
/// payloads before extraction. Every downloaded file must have exactly one
/// official digest entry, and that entry must equal the corresponding plan
/// digest. A missing, ambiguous, or disagreeing entry fails closed.
pub fn validate_plan_digests(
    component: &str,
    downloaded_files: &[PathBuf],
    digests: &std::collections::HashMap<PathBuf, String>,
    plan: &InstallPlanDocument,
) -> Result<()> {
    let planned: Vec<&plan::PlanPayload> = plan
        .resolved
        .payloads
        .iter()
        .filter(|payload| payload.component == component)
        .collect();
    if downloaded_files.len() != planned.len() {
        return Err(crate::error::MsvcKitError::Other(format!(
            "Install plan mismatch for {component}: downloaded {} files but the plan pins {}",
            downloaded_files.len(),
            planned.len()
        )));
    }
    for file in downloaded_files {
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let payload = planned
            .iter()
            .find(|payload| payload.file_name == name)
            .ok_or_else(|| {
                crate::error::MsvcKitError::Other(format!(
                    "Install plan mismatch for {component}: downloaded file {name:?} is not pinned by the plan"
                ))
            })?;
        let expected_sha = payload.sha256.as_deref().ok_or_else(|| {
            crate::error::MsvcKitError::Other(format!(
                "Install plan payload {name} has no digest to verify against"
            ))
        })?;
        let matches: Vec<&String> = digests
            .iter()
            .filter(|(key, _)| *key == file || key.file_name() == file.file_name())
            .map(|(_, digest)| digest)
            .collect();
        if matches.len() != 1 {
            return Err(crate::error::MsvcKitError::Other(format!(
                "Install plan payload {name}: expected exactly one official downloader digest, found {}",
                matches.len()
            )));
        }
        if !matches[0].eq_ignore_ascii_case(expected_sha) {
            return Err(crate::error::MsvcKitError::Other(format!(
                "Install plan payload {name}: downloader digest {} disagrees with plan digest {}",
                matches[0], expected_sha
            )));
        }
    }
    Ok(())
}

/// Shared execution boundary for CLI `plan apply`: verify downloaded bytes
/// and downloader-provided official digests against the plan, then extract
/// through the digest-aware transaction path. Both the CLI and regression
/// tests call this helper so the tested path is the production path.
#[doc(hidden)]
pub async fn apply_download_with_plan(
    component: &str,
    info: &mut InstallInfo,
    digests: &std::collections::HashMap<PathBuf, String>,
    plan: &InstallPlanDocument,
    profile: crate::installer::pruning::PruningProfile,
) -> Result<()> {
    verify_downloaded_against_plan(component, &info.downloaded_files, plan).await?;
    validate_plan_digests(component, &info.downloaded_files, digests, plan)?;
    match component {
        "msvc" => extract_and_finalize_msvc_with_digests_and_profile(info, digests, profile).await,
        "sdk" => extract_and_finalize_sdk_with_digests_and_profile(info, digests, profile).await,
        other => Err(crate::error::MsvcKitError::Other(format!(
            "Unsupported apply component {other:?}"
        ))),
    }
}

/// Extract MSVC packages and finalize InstallInfo with actual version
///
/// This function:
/// 1. Extracts downloaded packages to the target directory
/// 2. Scans for the MSVC version directory to get the full version number
/// 3. Updates InstallInfo with the complete version and correct paths
/// Install MSVC through a journaled transaction using verified payload
/// digests from the download context. This is the default path for the CLI and
/// bundle; the public [`extract_and_finalize_msvc`] keeps the legacy
/// extraction path for library callers that do not carry digests.
#[doc(hidden)]
pub async fn extract_and_finalize_msvc_with_digests(
    info: &mut InstallInfo,
    digests: &std::collections::HashMap<PathBuf, String>,
) -> Result<()> {
    extract_and_finalize_msvc_with_digests_and_profile(
        info,
        digests,
        crate::installer::pruning::PruningProfile::Full,
    )
    .await
}

/// Like [`extract_and_finalize_msvc_with_digests`] but with an explicit
/// staging-only pruning profile (spec 06 section 1.5).
#[doc(hidden)]
pub async fn extract_and_finalize_msvc_with_digests_and_profile(
    info: &mut InstallInfo,
    digests: &std::collections::HashMap<PathBuf, String>,
    profile: crate::installer::pruning::PruningProfile,
) -> Result<()> {
    let target_dir = &info.install_path;
    tracing::info!("Extracting MSVC packages to {:?}", target_dir);

    transaction::recover_pending(target_dir).await?;
    let arch = info.arch;
    let mut tx =
        transaction::Transaction::begin(target_dir, "download", transaction::FaultHook::none())?;
    let mut staged = tx
        .stage_package("msvc", &info.downloaded_files, digests, |_| true)
        .await?;
    // Record the selection (full version comes from the staged tree) so the
    // installed manifest can be verified/cleaned/repaired per selection.
    tx.set_selection(
        "msvc",
        &staged_msvc_version(&staged).unwrap_or_else(|| info.version.clone()),
        arch.msvc_host_dir(),
        &arch.to_string(),
    );
    {
        // §3 R: prune on the staged tree only, with the *selected* full
        // version, explicit host and target. `full` is the default and never
        // prunes; a caller with evidence may opt into another profile.
        let context = crate::installer::pruning::PruningContext {
            msvc_version: staged_msvc_version(&staged),
            sdk_version: None,
            host: Some(arch.msvc_host_dir().to_string()),
            target: Some(arch.to_string()),
            selected_arches: selected_arch_set(arch),
        };
        let removed = tx.prune_staged(&mut staged, profile, &context).await?;
        if !removed.is_empty() {
            tracing::info!("Pruned {} staged file(s) before commit", removed.len());
        }
    }
    let merged = tx.merge(std::slice::from_ref(&staged))?;
    if let Err(error) = tx.commit(&merged).await {
        if transaction::journal_has_committed(tx.journal_path()) {
            tracing::warn!("Transaction committed; post-commit step failed: {}", error);
        } else if let Err(rollback) = tx.rollback(&error.to_string()).await {
            tracing::error!("Rollback failed: {}", rollback);
        }
        return Err(error);
    }

    // Determine the full MSVC version from the committed tree.
    let vc_tools_path = target_dir.join("VC").join("Tools").join("MSVC");
    if vc_tools_path.exists() {
        let mut entries = tokio::fs::read_dir(&vc_tools_path).await?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    info.version = name.to_string();
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Derive the full MSVC toolset version from the staged file list, e.g.
/// `VC/Tools/MSVC/14.44.34823/bin/...` -> `14.44.34823`. Pruning runs before
/// the commit, so the target root does not have the tree yet.
fn staged_msvc_version(staged: &transaction::StagedPackage) -> Option<String> {
    for file in &staged.files {
        let rel = file.relative.to_string_lossy().replace('\\', "/");
        let lower = rel.to_ascii_lowercase();
        let prefix = "vc/tools/msvc/";
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Some(version) = rest.split('/').next() {
                if !version.is_empty() {
                    // Return the original-case component from the real path.
                    return Some(rest_original_component(&rel, prefix.len()));
                }
            }
        }
    }
    None
}

/// Take the first path component after `skip` from the original-case path.
fn rest_original_component(rel: &str, skip: usize) -> String {
    rel.get(skip..)
        .unwrap_or(rel)
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// The raw arch forms this install selected (for `selected_arches`).
fn selected_arch_set(arch: crate::version::Architecture) -> std::collections::BTreeSet<String> {
    let mut set = std::collections::BTreeSet::new();
    set.insert(arch.to_string());
    set
}

/// SDK counterpart of [`extract_and_finalize_msvc_with_digests`].
#[doc(hidden)]
pub async fn extract_and_finalize_sdk_with_digests(
    info: &InstallInfo,
    digests: &std::collections::HashMap<PathBuf, String>,
) -> Result<()> {
    extract_and_finalize_sdk_with_digests_and_profile(
        info,
        digests,
        crate::installer::pruning::PruningProfile::Full,
    )
    .await
}

/// Like [`extract_and_finalize_sdk_with_digests`] but with an explicit
/// staging-only pruning profile (spec 06 section 1.5).
#[doc(hidden)]
pub async fn extract_and_finalize_sdk_with_digests_and_profile(
    info: &InstallInfo,
    digests: &std::collections::HashMap<PathBuf, String>,
    profile: crate::installer::pruning::PruningProfile,
) -> Result<()> {
    let target_dir = &info.install_path;
    tracing::info!("Extracting Windows SDK packages to {:?}", target_dir);

    transaction::recover_pending(target_dir).await?;
    let arch = info.arch;
    let mut tx =
        transaction::Transaction::begin(target_dir, "download", transaction::FaultHook::none())?;
    let sdk_files = sdk_payloads_to_extract(&info.downloaded_files);
    let mut staged = tx
        .stage_package("sdk", &sdk_files, digests, |payload| {
            matches!(
                classify_sdk_payload_for_extraction(payload),
                SdkExtractionAction::Extract
            )
        })
        .await?;
    tx.set_selection(
        "sdk",
        &info.version,
        arch.msvc_host_dir(),
        &arch.to_string(),
    );
    {
        // §3 R: prune on the staged tree only, with the selected full version
        // and explicit host/target injected from the production context.
        let context = crate::installer::pruning::PruningContext {
            msvc_version: None,
            sdk_version: Some(info.version.clone()),
            host: Some(arch.msvc_host_dir().to_string()),
            target: Some(arch.to_string()),
            selected_arches: selected_arch_set(arch),
        };
        let removed = tx.prune_staged(&mut staged, profile, &context).await?;
        if !removed.is_empty() {
            tracing::info!("Pruned {} staged SDK file(s) before commit", removed.len());
        }
    }
    let merged = tx.merge(std::slice::from_ref(&staged))?;
    if let Err(error) = tx.commit(&merged).await {
        if transaction::journal_has_committed(tx.journal_path()) {
            tracing::warn!("Transaction committed; post-commit step failed: {}", error);
        } else if let Err(rollback) = tx.rollback(&error.to_string()).await {
            tracing::error!("Rollback failed: {}", rollback);
        }
        return Err(error);
    }
    Ok(())
}

pub async fn extract_and_finalize_msvc(info: &mut InstallInfo) -> Result<()> {
    let target_dir = &info.install_path;

    tracing::info!("Extracting MSVC packages to {:?}", target_dir);

    // Extract all packages
    extract_packages_with_progress(&info.downloaded_files, target_dir, "MSVC").await?;

    // Find the actual MSVC version directory and extract the full version number
    let vc_tools_path = target_dir.join("VC").join("Tools").join("MSVC");
    if vc_tools_path.exists() {
        // Find the version directory - this contains the full version number (e.g., 14.44.34823)
        let mut entries = tokio::fs::read_dir(&vc_tools_path).await?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                let dir_name = entry.file_name();
                if let Some(name) = dir_name.to_str() {
                    // The directory name is the full version (e.g., "14.44.34823")
                    info.version = name.to_string();
                    tracing::info!(
                        "Found MSVC version directory: {} (full version: {})",
                        entry.path().display(),
                        info.version
                    );
                    break;
                }
            }
        }
    }

    Ok(())
}

/// Extract SDK packages and finalize InstallInfo
///
/// This function:
/// 1. Extracts downloaded packages to the target directory
/// 2. Verifies the SDK installation path
pub async fn extract_and_finalize_sdk(info: &InstallInfo) -> Result<()> {
    let target_dir = &info.install_path;

    tracing::info!("Extracting Windows SDK packages to {:?}", target_dir);

    // SDK payloads include bootstrap EXEs and source CAB media. The CAB files must
    // stay beside their MSI files for msiexec, but they are not standalone archives
    // to unpack. Some optional SDK MSIs also fail administrative extraction while
    // being unnecessary for MSVC/Rust toolchains.
    let sdk_files = sdk_payloads_to_extract(&info.downloaded_files);
    extract_packages_with_progress(&sdk_files, target_dir, "Windows SDK").await?;

    Ok(())
}

/// Install MSVC components from downloaded files
///
/// This is a legacy function that extracts packages to install_path.
/// For new code, use extract_and_finalize_msvc() instead.
pub async fn install_msvc(info: &InstallInfo) -> Result<PathBuf> {
    tracing::info!(
        "Installing MSVC {} to {:?}",
        info.version,
        info.install_path
    );

    tokio::fs::create_dir_all(&info.install_path).await?;
    extract_packages_with_progress(&info.downloaded_files, &info.install_path, "MSVC").await?;

    Ok(info.install_path.clone())
}

/// Install Windows SDK components from downloaded files
///
/// This is a legacy function that extracts packages to install_path.
/// For new code, use extract_and_finalize_sdk() instead.
pub async fn install_sdk(info: &InstallInfo) -> Result<PathBuf> {
    tracing::info!(
        "Installing Windows SDK {} to {:?}",
        info.version,
        info.install_path
    );

    tokio::fs::create_dir_all(&info.install_path).await?;
    let sdk_files = sdk_payloads_to_extract(&info.downloaded_files);
    extract_packages_with_progress(&sdk_files, &info.install_path, "Windows SDK").await?;

    Ok(info.install_path.clone())
}

/// Clean up downloaded files after installation
pub async fn cleanup_downloads(info: &InstallInfo) -> Result<()> {
    for file in &info.downloaded_files {
        if file.exists() {
            tokio::fs::remove_file(file).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_test_zip(path: &Path, entry_name: &str, contents: &[u8]) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(entry_name, options).unwrap();
        std::io::Write::write_all(&mut zip, contents).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn sdk_extraction_keeps_cabs_and_skips_optional_msi_payloads() {
        let payloads = vec![
            PathBuf::from("downloads/sdk/26100_arm64/winsdksetup.exe"),
            PathBuf::from("downloads/sdk/26100_arm64/Installers/source.cab"),
            PathBuf::from("downloads/sdk/26100_arm64/Installers/Application Verifier arm64 External Package (DesktopEditions)-arm64_en-us.msi"),
            PathBuf::from("downloads/sdk/26100_arm64/Installers/WinRT Intellisense UAP - en-us-x86_en-us.msi"),
            PathBuf::from("downloads/sdk/26100_arm64/Installers/Windows SDK Desktop Headers arm64-x86_en-us.msi"),
        ];

        assert_eq!(
            classify_sdk_payload_for_extraction(&payloads[0]),
            SdkExtractionAction::SkipUnsupported
        );
        assert_eq!(
            classify_sdk_payload_for_extraction(&payloads[1]),
            SdkExtractionAction::KeepSourceMedia
        );
        assert_eq!(
            classify_sdk_payload_for_extraction(&payloads[2]),
            SdkExtractionAction::SkipOptional
        );
        assert_eq!(
            classify_sdk_payload_for_extraction(&payloads[3]),
            SdkExtractionAction::SkipOptional
        );
        assert_eq!(
            classify_sdk_payload_for_extraction(&payloads[4]),
            SdkExtractionAction::Extract
        );

        let extractable = sdk_payloads_to_extract(&payloads);
        assert_eq!(extractable, vec![payloads[4].clone()]);
    }

    #[tokio::test]
    async fn install_sdk_legacy_path_uses_sdk_payload_filter() {
        let temp = TempDir::new().unwrap();
        let install_path = temp.path().join("sdk");
        let info = InstallInfo {
            component_type: "sdk".to_string(),
            version: "10.0.26100.0".to_string(),
            install_path: install_path.clone(),
            downloaded_files: vec![
                temp.path().join("Installers").join("source.cab"),
                temp.path().join("Installers").join(
                    "Application Verifier x64 External Package (DesktopEditions)-x64_en-us.msi",
                ),
                temp.path()
                    .join("Installers")
                    .join("WinRT Intellisense UAP - en-us-x86_en-us.msi"),
            ],
            arch: Architecture::X64,
        };

        let installed = install_sdk(&info).await.unwrap();

        assert_eq!(installed, install_path);
        assert!(installed.exists());
    }

    #[tokio::test]
    async fn extraction_markers_include_source_fingerprint() {
        let temp = TempDir::new().unwrap();
        let first_dir = temp.path().join("downloads").join("sdk-1");
        let second_dir = temp.path().join("downloads").join("sdk-2");
        let target = temp.path().join("install");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let first_zip = first_dir.join("shared-name.zip");
        let second_zip = second_dir.join("shared-name.zip");
        write_test_zip(&first_zip, "first.txt", b"first");
        write_test_zip(&second_zip, "second.txt", b"second");

        extract_packages_with_progress(&[first_zip], &target, "test")
            .await
            .unwrap();
        extract_packages_with_progress(&[second_zip], &target, "test")
            .await
            .unwrap();

        assert!(target.join("first.txt").exists());
        assert!(target.join("second.txt").exists());

        let markers = std::fs::read_dir(target.join(".msvc-kit-extracted"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("shared-name.zip-")
            })
            .count();
        assert_eq!(markers, 2);
    }
}
