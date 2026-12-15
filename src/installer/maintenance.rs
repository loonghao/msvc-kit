//! Post-install maintenance: verify, clean (uninstall) and repair.
//!
//! These operations are the portable equivalent of the Windows Installer
//! File table: the installed manifest records every file a selection left on
//! disk with its digest, so verification can report drift, uninstall removes
//! only recorded files whose bytes still match, and repair re-extracts the
//! recorded payloads (the journaled transaction skips files that are already
//! correct).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::error::{MsvcKitError, Result};
use crate::installer::contracts::{
    CleanupJournalDocument, CleanupResolution, CleanupResolutionEntry, InstalledFileEntry,
    InstalledManifest, OwnershipIndexDocument, CLEANUP_JOURNAL_SCHEMA,
};
use crate::installer::lock_v2::{self, InstalledDiff};
use crate::installer::secure_fs::{EntryKind, SecureRoot, VerifiedRemoval};
use crate::installer::transaction;

/// Which installed selections a clean/uninstall applies to.
#[derive(Debug, Clone)]
pub enum CleanSelection {
    /// Every manifest recorded under the root.
    All,
    /// One component (`msvc` / `sdk`), optionally restricted to a version.
    Component {
        component: String,
        version: Option<String>,
    },
}

/// Result of a manifest-driven clean.
#[derive(Debug, Clone, Default)]
pub struct CleanReport {
    /// Files removed because the recorded digest still matched.
    pub removed: usize,
    /// Files kept because their bytes changed since install (never deleted).
    pub kept_modified: Vec<String>,
    /// Files kept because another installation still claims them (shared).
    pub kept_shared: Vec<String>,
    /// Files that were already absent.
    pub already_missing: usize,
    /// Manifests retired because their selection was cleaned.
    pub manifests_removed: Vec<String>,
    /// Install IDs whose cleanup could not complete (operational failure or
    /// unresolved ownership); their manifests and claims are preserved for
    /// retry and are NOT reported as cleaned.
    pub incomplete: Vec<String>,
    /// Non-fatal errors, reported instead of swallowed.
    pub errors: Vec<String>,
}

/// Result of a repair run.
#[derive(Debug, Clone, Default)]
pub struct RepairReport {
    pub install_id: String,
    pub diffs: Vec<InstalledDiff>,
    /// Files rewritten/skipped by the repair commit (created + replaced),
    /// when a repair was needed.
    pub repaired_files: Option<usize>,
}

/// Test-only fault injection for the manifest-driven clean path.
///
/// Mirrors the transaction [`transaction::FaultHook`]: it registers deterministic side
/// effects / failures at real operation boundaries (the per-file deletion, the
/// ownership-index write, and the manifest retirement), so a cleanup failure
/// is reproduced without timing. Production code uses [`CleanFaultHook::none`].
#[derive(Clone, Default)]
pub struct CleanFaultHook {
    before_delete: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    before_ownership_write: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    before_manifest_retirement: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
}

impl std::fmt::Debug for CleanFaultHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CleanFaultHook")
            .field("has_before_delete", &self.before_delete.is_some())
            .field(
                "has_before_ownership_write",
                &self.before_ownership_write.is_some(),
            )
            .field(
                "has_before_manifest_retirement",
                &self.before_manifest_retirement.is_some(),
            )
            .finish()
    }
}

impl CleanFaultHook {
    pub fn none() -> Self {
        Self::default()
    }

    /// Register a deterministic side effect that runs immediately before each
    /// identity-checked file deletion. Returning `Err` aborts that file's
    /// removal as an operational failure (the file is not deleted, the manifest
    /// is preserved). Test-only and hidden from the generated docs.
    #[doc(hidden)]
    pub fn before_delete(action: impl Fn() -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            before_delete: Some(std::sync::Arc::new(action)),
            ..Self::default()
        }
    }

    /// Register a deterministic side effect that runs immediately before the
    /// ownership index is persisted. Returning `Err` makes the index write
    /// fail, which must prevent a false successful uninstall. Test-only.
    #[doc(hidden)]
    pub fn before_ownership_write(action: impl Fn() -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            before_ownership_write: Some(std::sync::Arc::new(action)),
            ..Self::default()
        }
    }

    /// Register a deterministic side effect that runs immediately before a
    /// manifest is retired. Returning `Err` makes the retirement fail, which
    /// must be reported without removing the ownership data of the install.
    /// Test-only.
    #[doc(hidden)]
    pub fn before_manifest_retirement(
        action: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            before_manifest_retirement: Some(std::sync::Arc::new(action)),
            ..Self::default()
        }
    }

    fn before_delete_ref(&self) -> Option<&dyn Fn() -> Result<()>> {
        self.before_delete
            .as_deref()
            .map(|action| action as &dyn Fn() -> Result<()>)
    }

    fn fire(
        &self,
        hook: &Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    ) -> Result<()> {
        if let Some(action) = hook {
            action()?;
        }
        Ok(())
    }
}

/// Verify an installed selection against its manifest. Read-only: reports
/// missing/modified files and extra files inside the selection's directories.
pub async fn verify_installation(
    root: &Path,
    install_id: Option<&str>,
) -> Result<Vec<InstalledDiff>> {
    let manifest = lock_v2::load_installed_manifest(root, install_id)?;
    lock_v2::verify_installed_tree(root, &manifest).await
}

/// Manifest-driven uninstall: delete only files this selection recorded, and
/// only while their bytes still match the manifest AND no other installation
/// still claims them. Modified, unrecorded, shared, or unresolved files are
/// kept and reported. Never removes a whole shared directory.
///
/// Every filesystem access is anchored to an open handle for the installation
/// root: manifests are enumerated and read without following reparse points,
/// each recorded file is hashed through an open handle, and the deletion is
/// identity-checked (so the object that is deleted is the object whose bytes
/// were verified). Empty-directory
/// cleanup is parent-handle-relative and never recursive.
///
/// # Failure semantics (P1)
///
/// An **operational failure** (I/O error, quarantine failure, ownership-index
/// write failure, manifest-retirement failure) never retires the manifest and
/// never drops the affected ownership claims: the install is reported in
/// `CleanReport::incomplete` and its manifest and claims are preserved so a
/// later clean can converge. A file that is kept because it is **shared**
/// (another install claims it), **modified** (bytes drifted), or **unresolved**
/// (owner unknown) is a normal outcome, not a failure; the install's own claim
/// is dropped and the manifest may be retired.
pub async fn clean_installation(root: &Path, selection: &CleanSelection) -> Result<CleanReport> {
    clean_installation_hooked(root, selection, &CleanFaultHook::none()).await
}

/// Like [`clean_installation`], with a test-only fault hook at the deletion
/// boundary. Hidden from the generated docs: this is not a supported public
/// API and may change without notice.
#[doc(hidden)]
pub async fn clean_installation_hooked(
    root: &Path,
    selection: &CleanSelection,
    faults: &CleanFaultHook,
) -> Result<CleanReport> {
    let mut report = CleanReport::default();
    // A root that does not exist has nothing to clean.
    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error.into()),
    }
    let secure = SecureRoot::open(root)?;
    // Serialize with installers on the same root; the lock file is opened
    // through the anchored root, not re-resolved by path.
    let _lock = crate::toolchain_lock::lock_installation_secure(root, &secure)?;

    // Recover any object a previous Unix cleanup captured but could not
    // resolve. A stranded object is restored (or marked for human recovery)
    // before new deletions, so it is never overwritten by a later capture.
    // Windows deletion is not capture-based, so this has no equivalent there.
    #[cfg(not(windows))]
    secure.recover_quarantine()?;

    // Load (and in-memory reconstruct/migrate) the ownership index once for
    // the whole run. This is the authoritative shared-file record.
    let mut ownership = transaction::load_ownership_secure(&secure)?;
    // A missing/legacy index was rebuilt above. Clean is a mutating maintenance
    // operation, so make that reconstruction durable BEFORE any early return:
    // leaving only the in-memory copy would re-reconstruct on every run and,
    // worse, a crash could lose ownership evidence. Atomic write; if it fails,
    // the clean fails closed (no deletion based on unpersisted ownership).
    if !transaction::ownership_index_is_v2(&secure)? {
        transaction::persist_ownership_secure(&secure, &ownership)?;
    }

    let manifests_relative = Path::new(".msvc-kit").join(transaction::INSTALLED_MANIFESTS_DIR);
    let mut manifests: Vec<(PathBuf, InstalledManifest)> = Vec::new();
    match secure.classify_kind(&manifests_relative)? {
        None => return Ok(report),
        Some(EntryKind::Dir) => {
            for (name, kind) in secure.list_dir(&manifests_relative)? {
                let relative = manifests_relative.join(&name);
                if relative
                    .extension()
                    .and_then(|extension| extension.to_str())
                    != Some("json")
                {
                    continue;
                }
                let display = root.join(&relative).display().to_string();
                // A manifest that is a reparse point or not a regular file is
                // reported, never followed.
                if kind != EntryKind::File {
                    report
                        .errors
                        .push(format!("unreadable installed manifest: {display}"));
                    continue;
                }
                match secure.read_file(&relative) {
                    Ok(Some(bytes)) => match serde_json::from_slice::<InstalledManifest>(&bytes) {
                        Ok(manifest) => manifests.push((relative, manifest)),
                        Err(_) => report
                            .errors
                            .push(format!("unreadable installed manifest: {display}")),
                    },
                    Ok(None) => report
                        .errors
                        .push(format!("unreadable installed manifest: {display}")),
                    Err(error) => report.errors.push(format!(
                        "unreadable installed manifest: {display} ({error})"
                    )),
                }
            }
        }
        Some(_) => {
            return Err(MsvcKitError::Other(format!(
                "Installed manifests path is not a directory: {:?}",
                manifests_relative
            )))
        }
    }

    let mut empty_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    // Whether the in-memory ownership index changed (migration or drops).
    let mut ownership_dirty = false;

    for (manifest_relative, manifest) in manifests {
        if !selection_included(&manifest, selection) {
            continue;
        }
        let install_id = manifest.install_id.clone();
        // Strictly per-install resolution state. A path resolved by an earlier
        // manifest is NOT evidence that this install's file operation
        // succeeded: carrying it forward could drop this install's claim after
        // a last-owner deletion failure. Fresh set per iteration, never shared.
        let resolved_paths = ResolvedClaimPaths::default();
        let resolved = clean_one_manifest(
            &secure,
            &manifest,
            &mut ownership,
            resolved_paths,
            &mut empty_dirs,
            &mut report,
            faults,
        );
        match resolved {
            Ok(resolved) => {
                // Persist claim updates on EVERY branch that changed them —
                // including a partial clean with an operational failure. The
                // cleanup journal is already durable (clean_one_manifest wrote
                // it before returning), so the ownership index must reach disk
                // with it; otherwise a crash would leave the journal describing
                // drops that were never committed, or re-delete on retry.
                // Over-retention is safe; an unpersisted drop is not.
                if resolved.claims_dropped {
                    if let Err(error) = faults
                        .fire(&faults.before_ownership_write)
                        .and_then(|_| transaction::persist_ownership_secure(&secure, &ownership))
                    {
                        // Record the un-committed claim drops on the journal
                        // (over-retention on disk is the safe direction; this
                        // only makes the inconsistency diagnosable on retry).
                        report.errors.push(format!(
                            "failed to persist ownership index after cleaning {install_id}: {error}"
                        ));
                        let _ = transaction::mark_cleanup_ownership_uncommitted(
                            &secure,
                            &install_id,
                            &error.to_string(),
                        );
                        report.incomplete.push(install_id);
                        ownership_dirty = false;
                        continue;
                    }
                    ownership_dirty = false;
                }
                // The manifest may be retired only after the ownership index
                // is persisted, so an index write failure prevents a false
                // successful uninstall.
                if resolved.ready_to_retire && !resolved.had_failure {
                    if let Err(error) = faults.fire(&faults.before_manifest_retirement) {
                        report
                            .errors
                            .push(format!("failed to remove manifest: {error}"));
                        report.incomplete.push(install_id);
                        continue;
                    }
                    if secure.classify_kind(&manifest_relative)?.is_some() {
                        match secure.remove_file(&manifest_relative) {
                            Ok(()) => report.manifests_removed.push(
                                manifest_relative
                                    .file_stem()
                                    .and_then(|stem| stem.to_str())
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                            Err(error) => {
                                report
                                    .errors
                                    .push(format!("failed to remove manifest: {error}"));
                                report.incomplete.push(install_id);
                                continue;
                            }
                        }
                    }
                    if let Err(error) = transaction::discard_cleanup_journal(&secure, &install_id) {
                        report.errors.push(format!(
                            "failed to discard cleanup journal for {install_id}: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                report
                    .errors
                    .push(format!("cleanup of install {install_id} aborted: {error}"));
                report.incomplete.push(install_id);
                // A migration may have mutated the in-memory index before the
                // error; persist so the migration is not lost, then stop.
                if ownership_dirty {
                    let _ = transaction::persist_ownership_secure(&secure, &ownership);
                }
                continue;
            }
        }
    }
    // Remove now-empty directories, deepest first, one handle-anchored level
    // at a time; stop at the first non-empty or non-directory entry. The root
    // itself is never a candidate (relative paths always have a parent).
    let mut dirs: Vec<PathBuf> = empty_dirs.into_iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let mut current = dir;
        while !current.as_os_str().is_empty() {
            let is_directory = matches!(secure.classify_kind(&current), Ok(Some(EntryKind::Dir)));
            if !is_directory || secure.remove_empty_dir(&current).is_err() {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }
    }
    Ok(report)
}

/// Claim-resolution evidence produced by ONE `clean_one_manifest()` call.
///
/// A canonical path belongs here only when that installation's current attempt
/// resolved it safely (deleted, missing, shared, modified or non-regular).
/// The value is moved into [`transaction::drop_install_claims_in_place`] so a
/// resolution set from a different installation can never satisfy the
/// partial-clean mutation contract by accident.
#[derive(Debug, Default)]
pub(crate) struct ResolvedClaimPaths(std::collections::HashSet<String>);

impl ResolvedClaimPaths {
    fn insert(&mut self, key: String) {
        self.0.insert(key);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Expose the resolved canonical paths to the ownership-mutation boundary.
    /// The value is consumed by the caller, so evidence cannot be reused.
    pub(crate) fn into_inner(self) -> std::collections::HashSet<String> {
        self.0
    }
}

/// Clean one installed manifest: resolve every recorded file, then (only when
/// every file resolved without an operational failure) retire the manifest and
/// drop this install's ownership claims.
///
/// Returns `Ok(true)` when the in-memory ownership index was mutated (claims
/// dropped), `Ok(false)` when nothing changed. Returns `Err` only on an
/// unrecoverable error that prevents a later retry; the manifest and the
/// install's claims are preserved for a later retry, and the caller records
/// the install as incomplete.
fn clean_one_manifest(
    secure: &SecureRoot,
    manifest: &InstalledManifest,
    ownership: &mut OwnershipIndexDocument,
    mut resolved_paths: ResolvedClaimPaths,
    empty_dirs: &mut BTreeSet<PathBuf>,
    report: &mut CleanReport,
    faults: &CleanFaultHook,
) -> Result<ResolvedClean> {
    let install_id = manifest.install_id.clone();
    let mut journal = CleanupJournal::begin(secure, &install_id, &manifest.files)?;
    let mut had_operational_failure = false;
    let mut had_unresolved = false;

    for file in &manifest.files {
        let relative = match safe_relative(&file.path) {
            Some(relative) => relative,
            None => {
                report
                    .errors
                    .push(format!("refusing unsafe manifest path {:?}", file.path));
                had_operational_failure = true;
                continue;
            }
        };
        let key = OwnershipIndexDocument::canonical_key(&file.path);

        // --- Shared-ownership decision, before any deletion. ---
        // An unresolved entry has no trustworthy owner: fail closed.
        if ownership.is_unresolved(&key) {
            had_unresolved = true;
            report.errors.push(format!(
                "{}: ownership is unresolved; refusing to delete",
                file.path
            ));
            journal.record(&key, CleanupResolution::Unresolved, None)?;
            continue;
        }
        // Another install still claims this path: it is shared and must not
        // be deleted. Only this install's own claim is removed.
        let other_claimants = ownership.other_claimants(&key, &install_id);
        if !other_claimants.is_empty() {
            report.kept_shared.push(file.path.clone());
            journal.record(
                &key,
                CleanupResolution::Shared,
                Some(other_claimants.join(", ")),
            )?;
            // A shared file is a normal outcome: this install's claim is
            // dropped, the other install's claim and the file remain.
            resolved_paths.insert(key.clone());
            continue;
        }

        match secure.classify_kind(&relative)? {
            None => {
                report.already_missing += 1;
                journal.record(&key, CleanupResolution::Missing, None)?;
                resolved_paths.insert(key.clone());
                continue;
            }
            // A directory or reparse point is not ours to delete; keep it.
            Some(EntryKind::Reparse) | Some(EntryKind::Dir) => {
                report.kept_modified.push(file.path.clone());
                journal.record(&key, CleanupResolution::NotRegular, None)?;
                // A non-regular entry is intentionally preserved; the install
                // no longer owns it, so the claim is dropped.
                resolved_paths.insert(key.clone());
                continue;
            }
            Some(EntryKind::File) => {}
        }
        match remove_recorded_file(secure, &relative, &file.sha256, faults.before_delete_ref()) {
            Ok(VerifiedRemoval::Removed) => {
                report.removed += 1;
                if let Some(parent) = relative.parent() {
                    if !parent.as_os_str().is_empty() {
                        empty_dirs.insert(parent.to_path_buf());
                    }
                }
                journal.record(&key, CleanupResolution::Removed, None)?;
                resolved_paths.insert(key.clone());
            }
            Ok(VerifiedRemoval::Missing) => {
                report.already_missing += 1;
                journal.record(&key, CleanupResolution::Missing, None)?;
                resolved_paths.insert(key.clone());
            }
            Ok(VerifiedRemoval::Modified) | Ok(VerifiedRemoval::NotRegular) => {
                report.kept_modified.push(file.path.clone());
                journal.record(&key, CleanupResolution::Modified, None)?;
                // Modified bytes are intentionally preserved; the install no
                // longer owns the current bytes, so the claim is dropped.
                resolved_paths.insert(key.clone());
            }
            Ok(VerifiedRemoval::Substituted) => {
                // An active substitution is not a normal "modified file":
                // stop instead of continuing to delete under a tree whose
                // entries are being swapped.
                had_operational_failure = true;
                report.errors.push(format!(
                    "Refusing to continue uninstall: {:?} was substituted while it was being \
                     removed; the replacement was not deleted",
                    relative
                ));
                journal.record(
                    &key,
                    CleanupResolution::Failed,
                    Some("substituted".to_string()),
                )?;
            }
            Err(error) => {
                had_operational_failure = true;
                report
                    .errors
                    .push(format!("failed to remove {}: {error}", file.path));
                journal.record(&key, CleanupResolution::Failed, Some(error.to_string()))?;
            }
        }
    }

    // Persist the journal (accurate partial state) before any retirement.
    journal.persist(secure)?;

    if had_operational_failure || had_unresolved {
        // Do NOT retire the manifest. Drop only the claims that DID resolve
        // safely (deleted/missing/shared/modified files no longer need this
        // install's claim); the unresolved/failed files keep their claims and
        // the protection of this manifest.
        let claims_dropped = !resolved_paths.is_empty();
        transaction::drop_install_claims_in_place(ownership, &install_id, Some(resolved_paths));
        report.incomplete.push(install_id.clone());
        journal.record_failure(secure, had_operational_failure, had_unresolved)?;
        return Ok(ResolvedClean {
            claims_dropped,
            ready_to_retire: false,
            had_failure: true,
        });
    }

    // Every file resolved: drop this install's claims. The caller persists
    // the ownership index and only then retires the manifest, so an index
    // write failure prevents a false successful uninstall.
    transaction::drop_install_claims_in_place(ownership, &install_id, None);
    Ok(ResolvedClean {
        claims_dropped: true,
        ready_to_retire: true,
        had_failure: false,
    })
}

/// Hash one manifest-recorded file through an opened handle and delete only
/// that object. The digest read from the handle and the identity captured at
/// open time are handed to [`SecureRoot::remove_verified_hooked`], so a file
/// replaced between hashing and deletion is never deleted.
///
/// `hook` is a test-only injection point at the deletion boundary.
fn remove_recorded_file(
    secure: &SecureRoot,
    relative: &Path,
    expected_sha256: &str,
    hook: Option<&dyn Fn() -> Result<()>>,
) -> Result<VerifiedRemoval> {
    let Some(mut opened) = secure.open_read(relative)? else {
        return Ok(VerifiedRemoval::Missing);
    };
    let identity = opened.id;
    let actual = opened.hash()?;
    drop(opened);
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Ok(VerifiedRemoval::Modified);
    }
    secure.remove_verified_hooked(relative, identity, &actual, hook)
}

/// Repair a selection from its recorded payloads: verify, then re-run the
/// journaled install with the payloads found in the local download cache. The
/// transaction skips files whose bytes are already correct, so only missing or
/// damaged files are rewritten.
pub async fn repair_installation(root: &Path, install_id: Option<&str>) -> Result<RepairReport> {
    let manifest = lock_v2::load_installed_manifest(root, install_id)?;
    let report = RepairReport {
        install_id: manifest.install_id.clone(),
        diffs: lock_v2::verify_installed_tree(root, &manifest).await?,
        repaired_files: None,
    };
    if report.diffs.is_empty() {
        return Ok(report);
    }
    let selection = manifest.selection.as_ref().ok_or_else(|| {
        MsvcKitError::Other(
            "installed manifest has no selection metadata; repair needs a manifest written by a recent install"
                .to_string(),
        )
    })?;
    if manifest.payloads.is_empty() {
        return Err(MsvcKitError::Other(
            "installed manifest records no source payloads; repair cannot locate them".to_string(),
        ));
    }

    let mut payload_paths = Vec::new();
    let mut digests = std::collections::HashMap::new();
    for payload in &manifest.payloads {
        let found = find_cached_payload(root, &payload.file_name, &payload.sha256).await?;
        match found {
            Some(path) => {
                digests.insert(path.clone(), payload.sha256.clone());
                payload_paths.push(path);
            }
            None => {
                return Err(MsvcKitError::Other(format!(
                    "cannot repair: source payload {:?} ({}) is not in the download cache; run plan/apply to re-download",
                    payload.file_name, payload.sha256
                )))
            }
        }
    }

    let component = selection.component.clone();
    let arch: crate::version::Architecture =
        selection.target_arch.parse().map_err(MsvcKitError::Other)?;
    let version = selection.version.clone();

    let mut tx = transaction::Transaction::begin(root, "repair", transaction::FaultHook::none())?;
    tx.authorize_repair(manifest.files.iter().map(|file| file.path.clone()));
    let mut staged = tx
        .stage_package(&component, &payload_paths, &digests, |payload| {
            if component == "sdk" {
                matches!(
                    crate::installer::classify_sdk_payload_for_extraction(payload),
                    crate::installer::SdkExtractionAction::Extract
                )
            } else {
                true
            }
        })
        .await?;
    tx.set_selection(
        &component,
        &version,
        arch.msvc_host_dir(),
        &arch.to_string(),
    );
    let context = crate::installer::pruning::PruningContext {
        msvc_version: if component == "msvc" {
            Some(version.clone())
        } else {
            None
        },
        sdk_version: if component == "sdk" {
            Some(version.clone())
        } else {
            None
        },
        host: Some(arch.msvc_host_dir().to_string()),
        target: Some(arch.to_string()),
        selected_arches: [arch.to_string()].iter().cloned().collect(),
    };
    let _ = tx
        .prune_staged(
            &mut staged,
            crate::installer::pruning::PruningProfile::Full,
            &context,
        )
        .await?;
    let merged = tx.merge(std::slice::from_ref(&staged))?;
    let repaired = match tx.commit(&merged).await {
        Ok(outcome) => outcome.created + outcome.replaced,
        Err(error) => {
            if transaction::journal_has_committed(tx.journal_path()) {
                tracing::warn!("Repair committed; post-commit step failed: {}", error);
            } else if let Err(rollback) = tx.rollback(&error.to_string()).await {
                tracing::error!("Repair rollback failed: {}", rollback);
            }
            return Err(error);
        }
    };
    Ok(RepairReport {
        repaired_files: Some(repaired),
        ..report
    })
}

fn selection_included(manifest: &InstalledManifest, selection: &CleanSelection) -> bool {
    match (selection, &manifest.selection) {
        (CleanSelection::All, _) => true,
        (CleanSelection::Component { component, version }, Some(current)) => {
            &current.component == component
                && version
                    .as_ref()
                    .is_none_or(|wanted| &current.version == wanted)
        }
        // Legacy manifests without selection metadata are not targeted by a
        // component clean; `--all` still covers them.
        (CleanSelection::Component { .. }, None) => false,
    }
}

fn safe_relative(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('/', std::path::MAIN_SEPARATOR_STR);
    let relative = PathBuf::from(&normalized);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(relative)
}

/// The outcome of resolving one manifest's files (before retirement).
struct ResolvedClean {
    /// Whether any ownership claims were dropped (the index is dirty).
    claims_dropped: bool,
    /// Whether every file resolved (no operational failure, no unresolved
    /// owner) and the manifest may be retired.
    ready_to_retire: bool,
    /// Whether an operational failure or unresolved ownership was encountered.
    had_failure: bool,
}

/// The explicit, recoverable state of one manifest-driven uninstall.
///
/// A journal is written write-ahead with the pending path list and updated as
/// each file resolves, so an interrupted or failed cleanup can be resumed and
/// reported accurately instead of silently losing metadata. It lives under
/// `.msvc-kit/cleanup/cleanup-<install-id>.json` and is discarded only when
/// the install is fully cleaned (manifest retired and claims dropped).
struct CleanupJournal {
    document: CleanupJournalDocument,
}

impl CleanupJournal {
    /// Begin a cleanup journal for an install, resuming a prior interrupted
    /// journal when present (its pending list is the set of paths not yet
    /// resolved by the previous run).
    fn begin(secure: &SecureRoot, install_id: &str, files: &[InstalledFileEntry]) -> Result<Self> {
        let prior = transaction::load_cleanup_journal(secure, install_id)?;
        let pending: Vec<String> = match &prior {
            Some(prior) if !prior.pending.is_empty() => prior.pending.clone(),
            _ => files
                .iter()
                .map(|file| OwnershipIndexDocument::canonical_key(&file.path))
                .collect(),
        };
        let document = CleanupJournalDocument {
            schema: CLEANUP_JOURNAL_SCHEMA.to_string(),
            install_id: install_id.to_string(),
            pending,
            resolved: Vec::new(),
            errors: Vec::new(),
            updated_at: chrono::Utc::now(),
        };
        let journal = Self { document };
        journal.persist(secure)?;
        Ok(journal)
    }

    fn record(
        &mut self,
        key: &str,
        outcome: CleanupResolution,
        detail: Option<String>,
    ) -> Result<()> {
        self.document.pending.retain(|path| path != key);
        self.document.resolved.push(CleanupResolutionEntry {
            path: key.to_string(),
            outcome,
            detail,
        });
        self.document.updated_at = chrono::Utc::now();
        Ok(())
    }

    fn persist(&self, secure: &SecureRoot) -> Result<()> {
        transaction::persist_cleanup_journal(secure, &self.document)
    }

    fn record_failure(
        &mut self,
        secure: &SecureRoot,
        operational: bool,
        unresolved: bool,
    ) -> Result<()> {
        let mut reasons = Vec::new();
        if operational {
            reasons.push("operational failure");
        }
        if unresolved {
            reasons.push("unresolved ownership");
        }
        let kind = if reasons.is_empty() {
            "unresolved state".to_string()
        } else {
            reasons.join(" and ")
        };
        self.document
            .errors
            .push(format!("{kind}; manifest and claims preserved for retry"));
        self.document.updated_at = chrono::Utc::now();
        self.persist(secure)
    }
}

/// Find a payload by file name under the root's download cache, accepting it
/// only when its bytes hash to the recorded digest.
async fn find_cached_payload(
    root: &Path,
    file_name: &str,
    sha256: &str,
) -> Result<Option<PathBuf>> {
    let downloads = root.join("downloads");
    let mut stack = vec![downloads];
    let mut matches = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some(file_name) {
                matches.push(path);
            }
        }
    }
    for candidate in matches {
        let actual = crate::downloader::hash::compute_file_hash(&candidate).await?;
        if actual.eq_ignore_ascii_case(sha256) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installer::secure_fs::ObjectId;
    use sha2::{Digest as _, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn sha(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    fn file_link(link: &std::path::Path, target: &std::path::Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (link, target);
            false
        }
    }

    fn dir_link(link: &std::path::Path, target: &std::path::Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (link, target);
            false
        }
    }

    fn open_identity(root: &std::path::Path, relative: &str) -> (ObjectId, String) {
        let secure = SecureRoot::open(root).unwrap();
        let mut opened = secure
            .open_read(std::path::Path::new(relative))
            .unwrap()
            .unwrap();
        let id = opened.id;
        let hash = opened.hash().unwrap();
        (id, hash)
    }

    #[test]
    fn normal_removal_deletes_exactly_the_verified_object() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"payload").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();

        let outcome = secure
            .remove_verified_hooked(std::path::Path::new("file.txt"), id, &hash, None)
            .unwrap();
        assert_eq!(outcome, VerifiedRemoval::Removed);
        assert!(
            !root.join("file.txt").exists(),
            "the verified object must be gone"
        );
        let remaining: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ".msvc-kit")
            .collect();
        assert!(remaining.is_empty(), "unexpected files: {remaining:?}");
    }

    #[test]
    fn removal_keeps_a_file_modified_after_hashing() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"original").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();
        let root_for_hook = root.to_path_buf();

        let outcome = secure
            .remove_verified_hooked(
                std::path::Path::new("file.txt"),
                id,
                &hash,
                Some(&|| {
                    std::fs::write(root_for_hook.join("file.txt"), b"tampered")?;
                    Ok(())
                }),
            )
            .unwrap();

        assert_eq!(outcome, VerifiedRemoval::Modified);
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"tampered",
            "the modified file must be preserved at its original path"
        );
    }

    #[test]
    fn removal_keeps_a_file_replaced_by_a_symlink_after_hashing() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        std::fs::write(root.join("file.txt"), b"original").unwrap();
        let (id, hash) = open_identity(&root, "file.txt");
        let secure = SecureRoot::open(&root).unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_for_hook = Arc::clone(&swapped);

        let outcome = secure.remove_verified_hooked(
            std::path::Path::new("file.txt"),
            id,
            &hash,
            Some(&move || {
                std::fs::remove_file(root_for_hook.join("file.txt"))?;
                swapped_for_hook.store(
                    file_link(&root_for_hook.join("file.txt"), &outside_for_hook),
                    Ordering::SeqCst,
                );
                Ok(())
            }),
        );
        if !swapped.load(Ordering::SeqCst) {
            eprintln!("SKIP: cannot create a file symlink on this host");
            return;
        }
        assert_eq!(outcome.unwrap(), VerifiedRemoval::NotRegular);
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"outside",
            "the symlink target must never be touched"
        );
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"outside",
            "the substitution is restored and left in place, not deleted"
        );
    }

    #[test]
    fn removal_is_anchored_when_a_parent_is_swapped_after_pin() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::write(root.join("a").join("b").join("file.txt"), b"payload").unwrap();
        let (id, hash) = open_identity(&root, "a/b/file.txt");
        let secure = SecureRoot::open(&root).unwrap();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(outside.join("b")).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_for_hook = Arc::clone(&swapped);

        let outcome = secure.remove_verified_hooked(
            std::path::Path::new("a/b/file.txt"),
            id,
            &hash,
            Some(&move || {
                let moved = root_for_hook.join("a-real");
                if std::fs::rename(root_for_hook.join("a"), &moved).is_err() {
                    return Ok(());
                }
                swapped_for_hook.store(
                    dir_link(&root_for_hook.join("a"), &outside_for_hook),
                    Ordering::SeqCst,
                );
                Ok(())
            }),
        );
        if !swapped.load(Ordering::SeqCst) {
            eprintln!("SKIP: cannot create a directory reparse point");
            return;
        }
        assert_eq!(outcome.unwrap(), VerifiedRemoval::Removed);
        assert!(
            !root.join("a-real").join("b").join("file.txt").exists(),
            "the pinned real directory must lose the verified file"
        );
        assert!(
            !outside.join("b").join("file.txt").exists(),
            "the delete must never follow the swapped parent"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep",
            "the reparse target must be untouched"
        );
    }

    #[test]
    fn removal_detects_identity_substitution_with_identical_bytes() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"identical").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();
        let root_for_hook = root.to_path_buf();

        let outcome = secure
            .remove_verified_hooked(
                std::path::Path::new("file.txt"),
                id,
                &hash,
                Some(&|| {
                    std::fs::rename(
                        root_for_hook.join("file.txt"),
                        root_for_hook.join("stashed.txt"),
                    )?;
                    std::fs::write(root_for_hook.join("file.txt"), b"identical")?;
                    Ok(())
                }),
            )
            .unwrap();

        assert_eq!(outcome, VerifiedRemoval::Substituted);
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"identical",
            "the replacement is not deleted"
        );
        assert_eq!(
            std::fs::read(root.join("stashed.txt")).unwrap(),
            b"identical",
            "the original object is untouched"
        );
    }

    #[test]
    fn removal_reports_missing_and_non_regular_entries() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::create_dir(root.join("directory")).unwrap();
        std::fs::write(root.join("probe"), b"x").unwrap();
        let (id, hash) = open_identity(root, "probe");
        let secure = SecureRoot::open(root).unwrap();

        assert_eq!(
            secure
                .remove_verified_hooked(std::path::Path::new("absent"), id, &hash, None)
                .unwrap(),
            VerifiedRemoval::Missing
        );
        assert_eq!(
            secure
                .remove_verified_hooked(std::path::Path::new("directory"), id, &hash, None)
                .unwrap(),
            VerifiedRemoval::NotRegular
        );
        assert!(
            root.join("directory").is_dir(),
            "the directory must survive"
        );
    }

    #[test]
    fn remove_recorded_file_deletes_matching_bytes_and_keeps_drift() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"payload").unwrap();
        let secure = SecureRoot::open(root).unwrap();
        let hash = sha(b"payload");

        assert_eq!(
            remove_recorded_file(&secure, std::path::Path::new("file.txt"), &hash, None).unwrap(),
            VerifiedRemoval::Removed
        );
        assert!(!root.join("file.txt").exists());

        std::fs::write(root.join("file.txt"), b"changed").unwrap();
        assert_eq!(
            remove_recorded_file(&secure, std::path::Path::new("file.txt"), &hash, None).unwrap(),
            VerifiedRemoval::Modified
        );
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"changed",
            "drifted bytes are preserved"
        );
    }
}
