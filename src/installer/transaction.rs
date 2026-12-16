//! File-level install transactions (spec 05 §6-8, spec 02 §6).
//!
//! A transaction extracts packages into a per-transaction workspace under
//! `.msvc-kit/transactions/<tx-id>/`, merges the staged package trees with
//! collision detection, and commits file-by-file with a write-ahead journal:
//! every backup/install decision is journaled before it happens and
//! acknowledged after, so recovery can always distinguish "journal says the
//! action ran" from "the action actually ran" by hashing the file system.
//!
//! Invariants enforced here (spec I-001/I-002/I-006):
//! - the shared install root is never replaced or cleared; only files this
//!   transaction owns (created, planned, or adopted from a legacy msvc-kit
//!   root with backup) are touched;
//! - unknown existing files are never overwritten (they become
//!   `UnownedPathConflict` during the pre-pass, before any mutation);
//! - a failed transaction either rolls back to the previous bytes or
//!   persists a `needs_recovery` state that refuses new transactions until
//!   `recover_pending` resolves it (idempotently).
//!
//! # Filesystem security
//!
//! Every mutation in this module is performed through the crate-private
//! `secure_fs` layer,
//! which anchors operations to an open handle for the installation root and
//! resolves each path component relative to an opened directory handle
//! without following symlinks, junctions, or other reparse points. The
//! mutation itself (create, rename, unlink) is applied relative to the pinned
//! parent handle, so a directory entry swapped after validation cannot
//! redirect it outside the root. This replaces the previous design, which
//! validated a path and then called path-based `std::fs` operations and had a
//! residual check-to-use window between them.
//!
//! See `docs/SECURE-FILESYSTEM-AUDIT.md` for the threat model, the guarantee
//! boundaries, and the platform implementations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::contracts::{
    CleanupJournalDocument, InstalledFileEntry, InstalledManifest, JournalEvent, JournalEventKind,
    ManifestPayload, ManifestSelection, OwnershipClaim, OwnershipEntry, OwnershipIndexDocument,
    OwnershipIndexDocumentV1, TransactionState, CLEANUP_JOURNAL_SCHEMA, INSTALLED_MANIFEST_SCHEMA,
    OWNERSHIP_INDEX_SCHEMA, OWNERSHIP_INDEX_SCHEMA_V1, TRANSACTION_JOURNAL_SCHEMA,
};
use super::secure_fs::{EntryKind, SecureRoot};
use crate::downloader::hash::compute_file_hash;
use crate::error::{MsvcKitError, Result};
/// Process-wide set of roots with a live `Transaction`. A second transaction
/// for the same root in the same process is refused as busy instead of
/// interleaving with (or recovering) the first. Cross-process exclusion is
/// covered separately by the installation file lock.
static ACTIVE_TX_ROOTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::OnceLock::new();

fn active_tx_roots() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    ACTIVE_TX_ROOTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub(crate) const TRANSACTIONS_DIR: &str = "transactions";
pub(crate) const INSTALLED_MANIFESTS_DIR: &str = "installed-manifests";
pub(crate) const OWNERSHIP_FILE: &str = "ownership.json";
pub(crate) const JOURNAL_FILE: &str = "journal.jsonl";
pub(crate) const NEEDS_RECOVERY_FILE: &str = "needs-recovery.json";
pub(crate) const CLEANUP_DIR: &str = "cleanup";
/// The per-install cleanup journal file name (`cleanup-<install-id>.json`).
pub(crate) fn cleanup_journal_name(install_id: &str) -> String {
    format!("cleanup-{install_id}.json")
}
/// Quarantine directory base (Unix identity-checked deletion staging).
#[cfg(not(windows))]
pub(crate) const CLEAN_QUARANTINE_DIR: &str = "clean-quarantine";

/// Where a fault injection (or real failure) sits in the transaction
/// lifecycle. Used by tests (spec 08 §10) and by failure diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultPoint {
    AfterWorkspaceCreated,
    AfterJournalHeader,
    AfterPackageStaged,
    AfterMerge,
    BeforeBackup,
    AfterBackup,
    BeforeInstall,
    AfterInstall,
    /// Fires after the destination parent directory handle has been pinned
    /// and immediately before the file is created. A directory entry swapped
    /// here is *not* followed: the create is applied relative to the pinned
    /// parent handle, so the mutation cannot escape the root. Tests use this
    /// to prove the race-resistant primitive rather than a repeated check.
    AfterInstallCheck,
    /// Fires after the source and destination directory handles have been
    /// pinned (and the source digest re-verified through its handle) and
    /// immediately before the rename in the replace path. Same handle-anchored
    /// guarantee as [`FaultPoint::AfterInstallCheck`].
    AfterBackupCheck,
    BeforeOwnershipWrite,
    BeforeInstalledManifestWrite,
    BeforeCommittedMarker,
    AfterCommittedMarker,
    BeforeCleanup,
}

/// A test-only side effect registered to run at a fault point.
type FaultAction = Arc<dyn Fn() + Send + Sync>;

/// Points at which a transaction must fail (after doing everything up to and
/// including the named step). Empty = normal operation.
///
/// `FaultHook` is a test-only control surface: it both records fault points
/// (an error is returned when the point is hit) and can run a registered
/// side effect at a point (used to deterministically change the file system
/// *between* a transaction's pre-write re-check and the write itself, to
/// reproduce TOCTOU races). Production code always uses [`FaultHook::none`].
///
/// This type is part of the public API only because `Transaction::begin`
/// accepts it; the action-registration entry point is hidden from the
/// generated docs and is not covered by semver (test-only).
#[derive(Clone, Default)]
pub struct FaultHook {
    points: Arc<Mutex<Vec<FaultPoint>>>,
    actions: Arc<Mutex<Vec<(FaultPoint, FaultAction)>>>,
}

impl std::fmt::Debug for FaultHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let points = self.points.lock().expect("fault hook mutex poisoned");
        let actions = self.actions.lock().expect("fault hook mutex poisoned");
        f.debug_struct("FaultHook")
            .field("points", &*points)
            .field("action_count", &actions.len())
            .finish()
    }
}

impl FaultHook {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn with_points(points: &[FaultPoint]) -> Self {
        Self {
            points: Arc::new(Mutex::new(points.to_vec())),
            actions: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Register a test-only side effect that runs when `point` is hit, before
    /// the fault check. Used to inject a deterministic file-system change at
    /// an exact transaction boundary (e.g. swapping a target's parent
    /// directory for a reparse point between the pre-write re-check and the
    /// write), so a TOCTOU race is reproduced without sleeps or timing.
    ///
    /// Test-only and hidden from the generated docs: this is not a supported
    /// public API and may change without notice.
    #[doc(hidden)]
    pub fn with_action(point: FaultPoint, action: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            points: Arc::new(Mutex::new(Vec::new())),
            actions: Arc::new(Mutex::new(vec![(point, Arc::new(action))])),
        }
    }

    fn hit(&self, point: FaultPoint) -> Result<()> {
        let actions = self.actions.lock().expect("fault hook mutex poisoned");
        for (registered, action) in actions.iter() {
            if *registered == point {
                action();
            }
        }
        drop(actions);
        let active = self
            .points
            .lock()
            .expect("fault hook mutex poisoned")
            .clone();
        if active.contains(&point) {
            Err(MsvcKitError::Other(format!(
                "injected fault at {point:?}: transaction aborts here"
            )))
        } else {
            Ok(())
        }
    }

    pub fn is_armed(&self, point: FaultPoint) -> bool {
        self.points
            .lock()
            .expect("fault hook mutex poisoned")
            .contains(&point)
    }
}

/// One staged file with its content digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// Path relative to the package staging root.
    pub relative: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// One package extracted into the transaction workspace.
#[derive(Debug, Clone)]
pub struct StagedPackage {
    pub package_id: String,
    /// Files this package staged (empty when the extraction marker proved the
    /// package was already extracted, in which case the root is untouched).
    pub files: Vec<StagedFile>,
    /// True when a valid v2 extraction marker skipped the extraction.
    pub skipped_via_marker: bool,
}

/// One merged file ready to commit, with every package that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedFile {
    /// Path relative to the install root.
    pub relative: PathBuf,
    /// Absolute path in the staging workspace.
    pub staging_path: PathBuf,
    pub size: u64,
    pub sha256: String,
    pub owners: Vec<String>,
}

/// The merge result: deterministic file list with collision detection done.
#[derive(Debug, Clone, Default)]
pub struct MergedTree {
    pub files: Vec<MergedFile>,
}

/// Outcome summary of a committed transaction.
#[derive(Debug, Clone, Default)]
pub struct CommittedInstall {
    pub transaction_id: String,
    pub created: usize,
    pub replaced: usize,
    pub skipped: usize,
    /// Root-relative files this install wrote (created or replaced).
    pub written: Vec<String>,
}

/// What `recover_pending` found and did.
#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub transactions_examined: usize,
    pub rolled_back: Vec<String>,
    pub cleaned_staging: Vec<String>,
    pub cleaned_backups: Vec<String>,
    pub needs_recovery: Vec<String>,
}

/// A write-ahead journal record as persisted (one JSON object per line).
/// Header lines carry schema/ids; event lines carry the JournalEvent fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalLine {
    #[serde(rename = "type")]
    line_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<JournalEventKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_root: Option<String>,
    /// Exact backup file name (within this transaction's backup dir) for the
    /// event's path, when a backup was taken. Written on WillBackup/BackupDone
    /// so a crash between them and during recovery uses the precise identity
    /// instead of a fuzzy suffix match. Missing on old journals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_name: Option<String>,
}

pub(crate) fn msvc_kit_dir(root: &Path) -> PathBuf {
    root.join(".msvc-kit")
}

pub fn ownership_path(root: &Path) -> PathBuf {
    msvc_kit_dir(root).join(OWNERSHIP_FILE)
}

/// Encode a package ID into a safe single directory name (no separators,
/// no traversal, bounded length, content-addressed suffix for uniqueness).
fn safe_package_dir_name(package_id: &str) -> String {
    let sanitized: String = package_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(package_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("{sanitized}-{}", &digest[..8])
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Build a backup file name that is *uniquely* tied to one root-relative
/// install path.
///
/// P1 (v3): the old scheme truncated the content digest to 8 hex chars and
/// only escaped path separators, so the two distinct paths `a/b` and `a__b`
/// both produced names ending in `__a__b` that `find_backup` could not tell
/// apart. The full SHA-256 (64 hex chars) of the normalized lowercase key
/// that the ownership index uses makes the name injective: distinct keys
/// always yield distinct file names, and a bare key is tied to exactly one
/// backup file.
fn backup_file_name(key: &str) -> String {
    format!("{}__", sha256_hex(key.as_bytes()))
}

/// Whether a payload file is an MSI package (the only format whose bytes are
/// handed to the Windows Installer).
fn is_msi_payload(payload: &Path) -> bool {
    payload
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("msi"))
        .unwrap_or(false)
}

/// Look up the official SHA256 of a payload.
///
/// The map is keyed by the payload's path as it exists on disk. Paths are
/// compared exactly first and then by file name, so a caller that keyed the
/// map by the manifest payload name still resolves correctly.
fn official_digest_for(payload: &Path, digests: &HashMap<PathBuf, String>) -> Option<String> {
    if let Some(digest) = digests.get(payload) {
        return Some(digest.clone());
    }
    let file_name = payload.file_name()?;
    digests
        .iter()
        .find(|(key, _)| key.file_name() == Some(file_name))
        .map(|(_, digest)| digest.clone())
}

/// Open the install root as a secure anchor. Returns `None` when the root
/// does not exist yet (there is nothing a transaction could own there).
fn open_existing_root(root: &Path) -> Result<Option<SecureRoot>> {
    match std::fs::symlink_metadata(root) {
        Ok(_) => Ok(Some(SecureRoot::open(root)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Remove `install_id`'s claims from the document using the resolution evidence
/// produced by that installation's OWN current cleanup attempt.
///
/// Contract:
///
/// - `install_id` identifies the only installation whose claims may be removed.
/// - `resolved` holds canonical paths resolved during that installation's
///   current clean (deleted/missing/shared/modified/non-regular). It is passed
///   by value so resolution state from another installation cannot be reused.
/// - A path outside `resolved` keeps this installation's claim. A failed or
///   unresolved path must never appear in `resolved`.
/// - Shared-file resolution may drop the current installation's claim without
///   deleting the physical file; the other owners' claims are untouched.
/// - Unresolved entries are kept regardless, since their owner is unknown.
pub(crate) fn drop_install_claims_in_place(
    document: &mut OwnershipIndexDocument,
    install_id: &str,
    resolved: Option<crate::installer::maintenance::ResolvedClaimPaths>,
) {
    let resolved_paths =
        resolved.map(crate::installer::maintenance::ResolvedClaimPaths::into_inner);
    for entry in &mut document.entries {
        if let Some(paths) = &resolved_paths {
            if !paths.contains(&entry.path) {
                continue;
            }
        }
        if entry.unresolved {
            // An unresolved owner is never dropped: the path may be shared by
            // an install we cannot identify, and removing the only evidence
            // would let a later uninstall delete a still-owned file.
            continue;
        }
        entry.claims.retain(|claim| claim.install_id != install_id);
    }
    document
        .entries
        .retain(|entry| !entry.claims.is_empty() || entry.unresolved);
}

/// Load the ownership index through the secure root.
///
/// A missing index is conservatively reconstructed from installed manifests;
/// a pre-v2 index is migrated in memory to the v2 install-scoped model using
/// those manifests as the authoritative per-install record. Neither case is
/// persisted here — a caller that only reads (e.g. `commit`'s pre-pass) must
/// not write on a failed transaction. Use [`ownership_index_is_v2`] to decide
/// whether the caller should persist the loaded document.
pub(crate) fn load_ownership_secure(secure: &SecureRoot) -> Result<OwnershipIndexDocument> {
    let path = Path::new(".msvc-kit").join(OWNERSHIP_FILE);
    match secure.read_file(&path)? {
        None => {
            // A missing index is NOT proof of no ownership: installed
            // manifests may still record several installs that share files.
            // Reconstruct conservatively from them (strict: a corrupt manifest
            // fails closed). A genuinely fresh root (no manifests) yields an
            // empty v2 index. Persistence is the caller's decision: a reader
            // such as `commit`'s pre-pass must not write on a failed commit.
            reconstruct_ownership_from_manifests_secure(secure)
        }
        Some(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            match value["schema"].as_str() {
                Some(OWNERSHIP_INDEX_SCHEMA) => Ok(serde_json::from_value(value)?),
                Some(OWNERSHIP_INDEX_SCHEMA_V1) => {
                    // v1 package-ID `owners` are never reinterpreted as install
                    // IDs; the manifest-backed migration is returned in memory
                    // and persisted by the caller with its next write.
                    migrate_ownership_v1_secure(secure, serde_json::from_value(value)?)
                }
                Some(other) => Err(MsvcKitError::Other(format!(
                    "Refusing to read ownership index with unknown schema {other:?}"
                ))),
                None => Err(MsvcKitError::Other(
                    "Refusing to read ownership index without a schema marker".to_string(),
                )),
            }
        }
    }
}

/// Whether the on-disk ownership index is already a v2 document. When false
/// (missing or legacy schema), `load_ownership_secure` reconstructed/migrated
/// it in memory and a mutating caller should persist that result atomically.
pub(crate) fn ownership_index_is_v2(secure: &SecureRoot) -> Result<bool> {
    let path = Path::new(".msvc-kit").join(OWNERSHIP_FILE);
    let Some(bytes) = secure.read_file(&path)? else {
        return Ok(false);
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(value["schema"].as_str() == Some(OWNERSHIP_INDEX_SCHEMA))
}

/// Add install-scoped claims reconstructed from the installed manifests to a
/// set of ownership entries.
///
/// The manifests are the authoritative per-install record: each contributes
/// one claim `{install_id: manifest.install_id, package_ids: file.owners}` per
/// recorded file, deduplicated by install id and deterministically ordered.
/// `package_ids` are attribution only — they are never install IDs.
///
/// Fail-closed rule: if two manifests claim the same canonical path with
/// **different** digests or kinds, the entry is marked `unresolved` (kept but
/// undeletable) while every claim is retained for diagnosis. Identical bytes
/// from several installs are fine — that is the normal shared-file case.
fn add_manifest_claims(
    by_path: &mut HashMap<String, OwnershipEntry>,
    manifests: Vec<(PathBuf, InstalledManifest)>,
) {
    for (_, manifest) in manifests {
        let manifest_id = manifest.install_id.clone();
        for file in &manifest.files {
            let key = OwnershipIndexDocument::canonical_key(&file.path);
            let entry = by_path
                .entry(key.clone())
                .or_insert_with(|| OwnershipEntry {
                    path: key,
                    sha256: Some(file.sha256.clone()),
                    kind: file.kind.clone(),
                    claims: Vec::new(),
                    unresolved: false,
                });
            // Conflicting evidence about the same path makes it undeletable.
            // Keep the first digest (diagnostic) and every claim.
            if entry.sha256.as_deref() != Some(file.sha256.as_str()) || entry.kind != file.kind {
                entry.unresolved = true;
            }
            let claim = OwnershipClaim {
                install_id: manifest_id.clone(),
                package_ids: file.owners.clone(),
            };
            if !entry
                .claims
                .iter()
                .any(|existing| existing.install_id == claim.install_id)
            {
                entry.claims.push(claim);
            }
        }
    }
    for entry in by_path.values_mut() {
        entry.claims.sort_by(|a, b| a.install_id.cmp(&b.install_id));
        // A v1 entry not covered by any manifest has no recoverable owner.
        if entry.claims.is_empty() {
            entry.unresolved = true;
        }
    }
}

/// Reconstruct install-scoped claims for a pre-v2 ownership index.
///
/// A v1 `owners` field holds **package** IDs, never install IDs, so it is
/// never reinterpreted as install ownership. The entry's on-disk digest stays
/// the truth; manifests only supply install claims (see [`add_manifest_claims`]).
/// An unreadable/corrupt manifest is a hard error — ownership reconstruction
/// must never proceed from incomplete evidence.
fn migrate_ownership_v1_secure(
    secure: &SecureRoot,
    v1: OwnershipIndexDocumentV1,
) -> Result<OwnershipIndexDocument> {
    let manifests = read_all_manifests_secure(secure, true)?;
    let mut by_path: HashMap<String, OwnershipEntry> = HashMap::new();
    for entry in v1.entries {
        by_path.insert(
            entry.path.clone(),
            OwnershipEntry {
                path: entry.path,
                sha256: entry.sha256,
                kind: entry.kind,
                claims: Vec::new(),
                unresolved: false,
            },
        );
    }
    add_manifest_claims(&mut by_path, manifests);
    let mut entries: Vec<OwnershipEntry> = by_path.into_values().collect();
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(OwnershipIndexDocument {
        schema: OWNERSHIP_INDEX_SCHEMA.to_string(),
        entries,
    })
}

/// Reconstruct a v2 ownership index when `ownership.json` is absent but
/// installed manifests still exist. Losing the index must not make a shared
/// file look unowned and authorize deletion. Manifests are read strictly:
/// any corrupt/unreadable manifest fails the reconstruction closed. A
/// genuinely fresh root (no manifests) yields an empty v2 index.
fn reconstruct_ownership_from_manifests_secure(
    secure: &SecureRoot,
) -> Result<OwnershipIndexDocument> {
    let manifests = read_all_manifests_secure(secure, true)?;
    let mut by_path: HashMap<String, OwnershipEntry> = HashMap::new();
    add_manifest_claims(&mut by_path, manifests);
    let mut entries: Vec<OwnershipEntry> = by_path.into_values().collect();
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(OwnershipIndexDocument {
        schema: OWNERSHIP_INDEX_SCHEMA.to_string(),
        entries,
    })
}

/// Read every installed manifest through the secure root.
///
/// `strict` controls how unusable manifests are treated during ownership
/// reconstruction/migration. Ownership is derived *from* these manifests, so
/// silently skipping one that cannot be read or parsed could make a shared
/// file look unowned and authorize a wrongful deletion. When `strict`, any
/// `.json` entry that is unreadable or fails to parse is a hard error that
/// fails the whole reconstruction closed. Non-`.json` entries and non-file
/// directory entries are ignored (they are not manifests); a reparse point is
/// reported even in non-strict mode because following one is never safe.
fn read_all_manifests_secure(
    secure: &SecureRoot,
    strict: bool,
) -> Result<Vec<(PathBuf, InstalledManifest)>> {
    let dir = Path::new(".msvc-kit").join(INSTALLED_MANIFESTS_DIR);
    let mut manifests = Vec::new();
    let Some(kind) = secure.classify_kind(&dir)? else {
        return Ok(manifests);
    };
    if kind != EntryKind::Dir {
        return Err(MsvcKitError::Other(format!(
            "Installed manifests path is not a directory: {:?}",
            dir
        )));
    }
    for (name, kind) in secure.list_dir(&dir)? {
        // Only `.json` entries can be installed manifests.
        if !name.to_string_lossy().ends_with(".json") {
            continue;
        }
        let relative = dir.join(&name);
        if kind == EntryKind::Reparse {
            return Err(MsvcKitError::Other(format!(
                "Refusing to reconstruct ownership: installed manifest {:?} is a reparse point",
                relative
            )));
        }
        if kind != EntryKind::File {
            if strict {
                return Err(MsvcKitError::Other(format!(
                    "Refusing to reconstruct ownership: installed manifest {:?} is not a regular file",
                    relative
                )));
            }
            continue;
        }
        let bytes = secure.read_file(&relative)?.ok_or_else(|| {
            MsvcKitError::Other(format!(
                "Refusing to reconstruct ownership: installed manifest {:?} vanished while reading",
                relative
            ))
        })?;
        match serde_json::from_slice::<InstalledManifest>(&bytes) {
            Ok(manifest) => manifests.push((relative, manifest)),
            Err(error) => {
                if strict {
                    return Err(MsvcKitError::Other(format!(
                        "Refusing to reconstruct ownership: installed manifest {:?} is corrupt: {}",
                        relative, error
                    )));
                }
            }
        }
    }
    manifests.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(manifests)
}

/// Persist an ownership index through the secure root (atomic). The caller is
/// responsible for having loaded and migrated the index first; a caller that
/// loaded a v1 index and then persists writes the v2 schema, which is the
/// migration commit.
pub(crate) fn persist_ownership_secure(
    secure: &SecureRoot,
    document: &OwnershipIndexDocument,
) -> Result<()> {
    let path = Path::new(".msvc-kit").join(OWNERSHIP_FILE);
    let bytes = serde_json::to_vec_pretty(document)?;
    secure.write_file_atomic(&path, &bytes)
}

/// Load a cleanup journal for an install, or `None` when none was written
/// (the install was never cleaned before).
pub(crate) fn load_cleanup_journal(
    secure: &SecureRoot,
    install_id: &str,
) -> Result<Option<CleanupJournalDocument>> {
    let path = Path::new(".msvc-kit")
        .join(CLEANUP_DIR)
        .join(cleanup_journal_name(install_id));
    let Some(bytes) = secure.read_file(&path)? else {
        return Ok(None);
    };
    let document: CleanupJournalDocument = serde_json::from_slice(&bytes)?;
    if document.schema != CLEANUP_JOURNAL_SCHEMA {
        return Err(MsvcKitError::Other(format!(
            "Cleanup journal for {install_id} has unknown schema {:?}",
            document.schema
        )));
    }
    if document.install_id != install_id {
        return Err(MsvcKitError::Other(format!(
            "Cleanup journal for {install_id} is corrupt (claims {})",
            document.install_id
        )));
    }
    Ok(Some(document))
}

/// Persist a cleanup journal (atomic). Creates the control directory first.
pub(crate) fn persist_cleanup_journal(
    secure: &SecureRoot,
    document: &CleanupJournalDocument,
) -> Result<()> {
    let dir = Path::new(".msvc-kit").join(CLEANUP_DIR);
    secure.ensure_dir(&dir)?;
    let path = dir.join(cleanup_journal_name(&document.install_id));
    let bytes = serde_json::to_vec_pretty(document)?;
    secure.write_file_atomic(&path, &bytes)
}

/// Record on an install's cleanup journal that the ownership index was not
/// committed after a partial clean (the index write failed). This keeps the
/// journal and the on-disk ownership consistent to *diagnose* on retry —
/// without rolling back either — and makes the un-committed claim drops
/// explicit rather than silent. A no-op when no journal exists for the install.
pub(crate) fn mark_cleanup_ownership_uncommitted(
    secure: &SecureRoot,
    install_id: &str,
    reason: &str,
) -> Result<()> {
    if let Some(mut document) = load_cleanup_journal(secure, install_id)? {
        document.errors.push(format!(
            "ownership index write failed; claim drops not committed: {reason}"
        ));
        document.updated_at = chrono::Utc::now();
        persist_cleanup_journal(secure, &document)?;
    }
    Ok(())
}

/// Remove a cleanup journal once its install is fully cleaned.
pub(crate) fn discard_cleanup_journal(secure: &SecureRoot, install_id: &str) -> Result<()> {
    let dir = Path::new(".msvc-kit").join(CLEANUP_DIR);
    let path = dir.join(cleanup_journal_name(install_id));
    secure.remove_file(&path)?;
    // Best-effort: remove the control dir if it is now empty.
    if matches!(secure.classify_kind(&dir), Ok(Some(EntryKind::Dir))) {
        if let Ok(entries) = secure.list_dir(&dir) {
            if entries.is_empty() {
                let _ = secure.remove_empty_dir(&dir);
            }
        }
    }
    Ok(())
}

/// Legacy installation evidence, built only from *verifiable* credentials.
///
/// Historical msvc-kit receipts record download provenance (component,
/// version, payload names/hashes) but no installed-tree paths, so they cannot
/// yield a per-file ownership set. The only compatibility contract this
/// version can honour is the root-level adoption used before the ownership
/// index existed: a root with at least one *valid* legacy receipt or one valid
/// v2 extraction marker is adopted wholesale, with every replaced file backed
/// up in the transaction journal. A non-empty directory or a link to foreign
/// data is NOT such evidence.
#[derive(Debug, Default)]
struct LegacyOwnership {
    valid_evidence: bool,
}

/// Validate a legacy receipt's schema and fields without trusting its file
/// name or path. Both schema versions written by historical msvc-kit releases
/// are accepted; only a fully parsed, consistent record counts.
fn valid_legacy_receipt_secure(secure: &SecureRoot, relative: &Path) -> Result<bool> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyReceipt {
        schema: String,
        component: String,
        version: String,
        #[allow(dead_code)]
        arch: crate::Architecture,
        #[allow(dead_code)]
        host_arch: crate::Architecture,
        #[serde(default)]
        #[allow(dead_code)]
        vs_channel: Option<String>,
        #[allow(dead_code)]
        components: Vec<String>,
        #[allow(dead_code)]
        payloads: Vec<crate::toolchain_lock::LockedPayload>,
    }

    let Some(bytes) = secure.read_file(relative)? else {
        return Ok(false);
    };
    let Ok(receipt) = serde_json::from_slice::<LegacyReceipt>(&bytes) else {
        return Ok(false);
    };
    Ok(matches!(
        receipt.schema.as_str(),
        "msvc-kit.installation-receipt.v1" | "msvc-kit.installation-receipt.v2"
    ) && !receipt.component.is_empty()
        && !receipt.version.is_empty())
}

/// Validate a v2 extraction marker: name shape plus schema and source digest
/// inside the file. v1 markers ("&lt;name&gt;-&lt;16hex&gt;.done") never validate, exactly
/// using the same source fingerprint that legacy v2 markers used.
fn valid_legacy_marker_secure(secure: &SecureRoot, relative: &Path) -> Result<bool> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyMarker {
        schema: String,
        source_sha256: String,
        #[allow(dead_code)]
        source_name: String,
    }

    if !relative
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains("-v2-") && name.ends_with(".done"))
    {
        return Ok(false);
    }
    let Some(bytes) = secure.read_file(relative)? else {
        return Ok(false);
    };
    let Ok(marker) = serde_json::from_slice::<LegacyMarker>(&bytes) else {
        return Ok(false);
    };
    Ok(marker.schema == "msvc-kit.extraction-marker.v2" && marker.source_sha256.len() == 64)
}

/// Detect legacy msvc-kit management without following links or swallowing
/// errors. Every credential directory is opened as a real directory through
/// the secure root; a reparse point, an unexpected metadata error, or a
/// malformed credential is never treated as ownership evidence.
fn detect_legacy_ownership(secure: &SecureRoot) -> Result<LegacyOwnership> {
    let mut ownership = LegacyOwnership::default();

    let receipts = Path::new(".msvc-kit").join("receipts");
    if let Some(kind) = secure.classify(&receipts)? {
        if kind != EntryKind::Dir {
            return Err(MsvcKitError::Other(format!(
                "Legacy receipts path is not a directory: {:?}",
                receipts
            )));
        }
        for (name, kind) in secure.list_dir(&receipts)? {
            if kind != EntryKind::File {
                continue;
            }
            if valid_legacy_receipt_secure(secure, &receipts.join(&name))? {
                ownership.valid_evidence = true;
                break;
            }
        }
    }

    if ownership.valid_evidence {
        return Ok(ownership);
    }

    let markers = PathBuf::from(".msvc-kit-extracted");
    if let Some(kind) = secure.classify(&markers)? {
        if kind != EntryKind::Dir {
            return Err(MsvcKitError::Other(format!(
                "Legacy extraction-marker path is not a directory: {:?}",
                markers
            )));
        }
        for (name, kind) in secure.list_dir(&markers)? {
            if kind != EntryKind::File {
                continue;
            }
            if valid_legacy_marker_secure(secure, &markers.join(&name))? {
                ownership.valid_evidence = true;
                break;
            }
        }
    }

    Ok(ownership)
}

/// An active transaction. The caller must hold the install root lock.
#[derive(Debug)]
pub struct Transaction {
    root: PathBuf,
    tx_id: String,
    tx_dir: PathBuf,
    packages_dir: PathBuf,
    journal_path: PathBuf,
    /// Handle-anchored view of the install root. Every mutation goes through
    /// this anchor; a validated relative path is never converted back into an
    /// unprotected absolute path before the operation.
    secure: SecureRoot,
    /// `.msvc-kit/transactions/<tx-id>` relative to the install root.
    tx_relative: PathBuf,
    /// `.msvc-kit/transactions/<tx-id>/journal.jsonl` relative to the root.
    journal_relative: PathBuf,
    seq: u64,
    state: TransactionState,
    faults: FaultHook,
    /// Ownership entries added by this transaction (path -> entry), for
    /// rollback bookkeeping.
    ownership_added: HashMap<String, OwnershipEntry>,
    /// Canonical keys this transaction created or replaced (wrote new bytes),
    /// as opposed to skipped. A skipped file keeps bytes that may predate the
    /// ownership index, so an existing unresolved flag on it is preserved.
    recreated_keys: HashSet<String>,
    /// Held for the transaction lifetime so concurrent installers, bundle,
    /// clean and recovery on the same root serialize.
    _root_lock: Option<crate::toolchain_lock::RootLock>,
    /// Component selection this transaction installs, recorded in the
    /// installed manifest for scoped clean/verify/repair.
    selection: Option<ManifestSelection>,
    /// Source payloads staged by this transaction (manifest repair refs).
    payload_refs: Vec<ManifestPayload>,
    /// Files explicitly authorized for replacement by an installed manifest
    /// (a repair run). Without this, only a matching ownership entry allows
    /// replacing an existing file (see the unowned-conflict rule above).
    repair_authorized: Option<HashSet<String>>,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let canonical = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        if let Ok(mut active) = active_tx_roots().lock() {
            active.remove(&canonical);
        }
    }
}

impl Transaction {
    /// Begin a new transaction after verifying no unresolved state blocks it.
    ///
    /// This acquires the install root lock itself; `recover_pending` must have
    /// been run (this constructor re-checks for `needs_recovery` markers).
    pub fn begin(root: &Path, plan_id: &str, faults: FaultHook) -> Result<Self> {
        // The install root is created on first use (matching the historical
        // behavior where the installation lock file's create_dir_all created
        // it). The root path itself is the caller's trust anchor; everything
        // below it is created through the secure handle.
        match std::fs::symlink_metadata(root) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(root)?;
            }
            Err(error) => return Err(error.into()),
        }
        // Open the install root as the trust anchor and create the control
        // directory through it. A junction/symlink at `.msvc-kit` or
        // `transactions` is refused by the component walk, and the lock file
        // below is created relative to the pinned handle.
        let secure = SecureRoot::open(root)?;
        let ms_kit_relative = Path::new(".msvc-kit").to_path_buf();
        secure.ensure_dir(&ms_kit_relative)?;
        let transactions_relative = ms_kit_relative.join(TRANSACTIONS_DIR);
        secure.ensure_dir(&transactions_relative)?;
        // Unified lock protocol: hold the per-root installation lock for the
        // whole transaction so concurrent installers, bundle, clean and
        // recovery cannot interleave. The lock file is opened through the
        // secure root, so it cannot be redirected outside the control
        // directory.
        let root_lock = crate::toolchain_lock::lock_installation_secure(root, &secure)?;
        // Refuse to start when any transaction is in needs-recovery. Entries
        // are opened through the secure root, so an entry that is a reparse
        // point or not a real directory is refused.
        for (name, kind) in secure.list_dir(&transactions_relative)? {
            let entry_relative = transactions_relative.join(&name);
            if kind == EntryKind::Reparse {
                return Err(super::secure_fs::reparse(&entry_relative));
            }
            if kind != EntryKind::Dir {
                return Err(MsvcKitError::Other(format!(
                    "Refusing non-directory entry in transactions: {:?}",
                    entry_relative
                )));
            }
            let marker = entry_relative.join(NEEDS_RECOVERY_FILE);
            if secure.classify(&marker)?.is_some() {
                return Err(MsvcKitError::Other(format!(
                    "Transaction {} is in needs_recovery; re-running install                      auto-recovers it",
                    name.to_string_lossy()
                )));
            }
        }
        // A per-process monotonic nonce plus nanosecond clock makes
        // collisions effectively impossible even when the same process starts
        // twice within one second with the same plan. `create_dir` (not
        // `create_dir_all`) is the exclusive claim: an existing directory is
        // never reused or overwritten.
        static TX_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TX_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let nonce = format!("{:016x}{:08x}", nanos as u64, seq as u32);
        let tx_id = format!(
            "{}-{}-{}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S"),
            &sha256_hex(format!("{plan_id}|{}", std::process::id()).as_bytes())[..12],
            nonce
        );
        let tx_relative = transactions_relative.join(&tx_id);
        // Exclusive creation: never reuse or overwrite an existing tx dir.
        secure.create_dir(&tx_relative)?;
        secure.ensure_dir(&tx_relative.join("packages"))?;
        secure.ensure_dir(&tx_relative.join("backup"))?;
        let journal_relative = tx_relative.join(JOURNAL_FILE);
        let tx_dir = root.join(&tx_relative);
        let packages_dir = tx_dir.join("packages");
        let journal_path = tx_dir.join(JOURNAL_FILE);
        faults.hit(FaultPoint::AfterWorkspaceCreated)?;

        // Same-process same-plan serialization: refuse a second live
        // transaction for the same root and plan instead of interleaving with
        // (or recovering) the first. A different plan for the same root may
        // run sequentially; cross-process exclusion is the file lock.
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        {
            let mut active = active_tx_roots()
                .lock()
                .map_err(|_| MsvcKitError::Other("transaction registry poisoned".to_string()))?;
            if !active.insert(canonical) {
                return Err(MsvcKitError::Other(format!(
                    "another transaction is already active for {}; wait for it to finish before starting a new install",
                    root.display()
                )));
            }
        }
        let mut tx = Self {
            root: root.to_path_buf(),
            tx_id: tx_id.clone(),
            tx_dir,
            packages_dir,
            journal_path,
            secure,
            tx_relative,
            journal_relative,
            seq: 0,
            state: TransactionState::Created,
            faults,
            ownership_added: HashMap::new(),
            recreated_keys: HashSet::new(),
            _root_lock: Some(root_lock),
            selection: None,
            payload_refs: Vec::new(),
            repair_authorized: None,
        };
        tx.append_line(&JournalLine {
            line_type: "header".to_string(),
            sequence: None,
            kind: None,
            path: None,
            hash: None,
            recorded_at: None,
            schema: Some(TRANSACTION_JOURNAL_SCHEMA.to_string()),
            transaction_id: Some(tx_id),
            plan_id: Some(plan_id.to_string()),
            target_root: Some(root.to_string_lossy().into_owned()),
            backup_name: None,
        })?;
        tx.faults.hit(FaultPoint::AfterJournalHeader)?;
        Ok(tx)
    }

    pub fn transaction_id(&self) -> &str {
        &self.tx_id
    }

    pub fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    /// The transaction workspace directory (journal, packages, backup).
    pub fn tx_dir(&self) -> &Path {
        &self.tx_dir
    }

    /// Re-check the full boundary immediately before a write and create any
    /// missing parent directories one level at a time. This narrows the
    /// Verify a classification recorded in the pre-pass is still true, using
    /// the handle-anchored reader (a reparse point on the path is refused, a
    /// substituted file is detected by its digest). Returns the current hash
    /// (None = absent).
    async fn current_hash(
        &self,
        relative: &Path,
        expected_prepass: Option<&str>,
    ) -> Result<Option<String>> {
        let current = self.secure.hash_file(relative)?;
        match (current.as_deref(), expected_prepass) {
            (None, None) => {}
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => {}
            _ => {
                return Err(MsvcKitError::Other(format!(
                    "Target changed between pre-check and write: {:?}",
                    relative
                )))
            }
        }
        Ok(current)
    }

    fn append_line(&mut self, line: &JournalLine) -> Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        self.secure.append_file(&self.journal_relative, &bytes)?;
        if line.line_type == "event" {
            if let (Some(sequence), Some(kind)) = (&line.sequence, &line.kind) {
                self.seq = *sequence;
                self.state = state_for_event(*kind);
            }
        }
        Ok(())
    }

    fn append_event(
        &mut self,
        kind: JournalEventKind,
        path: &str,
        hash: Option<String>,
    ) -> Result<()> {
        self.append_event_with_backup(kind, path, hash, None)
    }

    /// Like [`Self::append_event`] but records the exact backup file name (within
    /// this transaction's backup dir) that a WillBackup/BackupDone event took,
    /// so recovery can restore the precise file even when two distinct paths
    /// sanitize to the same human-readable suffix (P1: `a/b` vs `a__b`).
    fn append_event_with_backup(
        &mut self,
        kind: JournalEventKind,
        path: &str,
        hash: Option<String>,
        backup_name: Option<String>,
    ) -> Result<()> {
        let event = JournalEvent {
            sequence: self.seq + 1,
            kind,
            path: path.to_string(),
            hash,
            backup_name,
            recorded_at: chrono::Utc::now(),
        };
        self.append_line(&JournalLine {
            line_type: "event".to_string(),
            sequence: Some(event.sequence),
            kind: Some(event.kind),
            path: Some(event.path.clone()),
            hash: event.hash.clone(),
            recorded_at: Some(event.recorded_at),
            schema: None,
            transaction_id: None,
            plan_id: None,
            target_root: None,
            backup_name: event.backup_name.clone(),
        })
    }

    /// Authorize replacing existing files that this installation's manifest
    /// recorded, even when their bytes changed since install. Repair uses
    /// this: it targets recorded files only and the transaction still backs
    /// the old bytes up, so rollback restores them.
    pub fn authorize_repair(&mut self, paths: impl IntoIterator<Item = String>) {
        self.repair_authorized = Some(
            paths
                .into_iter()
                .map(|path| path.replace('\\', "/").to_lowercase())
                .collect(),
        );
    }

    /// Record the component selection this transaction installs. It is
    /// written into the installed manifest so clean/verify/repair can scope
    /// themselves to this selection instead of guessing from path prefixes.
    pub fn set_selection(
        &mut self,
        component: &str,
        version: &str,
        host_arch: &str,
        target_arch: &str,
    ) {
        self.selection = Some(ManifestSelection {
            component: component.to_string(),
            version: version.to_string(),
            host_arch: host_arch.to_string(),
            target_arch: target_arch.to_string(),
        });
    }

    /// Extract one package's payloads into its own staging directory.
    ///
    /// A valid v2 extraction marker skips the extraction entirely (the
    /// package was installed before and the root is left untouched).
    ///
    /// `digests` maps a payload path to the *official* SHA256 of that
    /// payload (from the channel manifest / plan). MSI payloads MUST have an
    /// entry: the digest is re-verified immediately before the installer
    /// runs (G-4 / R3), so a payload with no official digest cannot be
    /// installed and is rejected instead of being passed through unverified.
    pub async fn stage_package(
        &mut self,
        package_id: &str,
        payload_files: &[PathBuf],
        digests: &HashMap<PathBuf, String>,
        classify: impl Fn(&Path) -> bool,
    ) -> Result<StagedPackage> {
        let dir_name = safe_package_dir_name(package_id);
        let package_relative = self.tx_relative.join("packages").join(&dir_name);
        self.secure.ensure_dir(&package_relative)?;
        // Anchor extraction to the package directory handle, reached from the
        // install-root handle. A junction planted at `packages` or above is
        // refused instead of receiving extracted files.
        let package_anchor = self.secure.subdir(&package_relative)?;

        let mut files = Vec::new();
        let skipped_via_marker = false;
        let mut extracted_any = false;

        for payload in payload_files {
            if !classify(payload) {
                continue;
            }
            let expected_sha256 = official_digest_for(payload, digests);
            if is_msi_payload(payload) && expected_sha256.is_none() {
                // G-4 (R3): an MSI without an official digest cannot be
                // verified before the installer runs, so it must not be
                // installed at all.
                return Err(MsvcKitError::Other(format!(
                    "Refusing to install {}: no official SHA256 is known for this MSI payload",
                    payload.display()
                )));
            }
            // Verify the official digest before the installer sees the file.
            // Download-time verification and the extraction moment are
            // separate; a payload replaced in between must not reach the
            // installer.
            if let Some(expected) = expected_sha256.as_deref() {
                let actual = compute_file_hash(payload).await?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(MsvcKitError::Other(format!(
                        "Refusing to install {}: SHA256 hash mismatch (expected {expected}, got {actual})",
                        payload.display()
                    )));
                }
            }
            // Record the source payload for repair before extraction. A
            // transaction always re-extracts from the payload so the staged
            // file list (and therefore the installed manifest) is the full
            // selection, never a marker-derived subset.
            let payload_sha256 = match expected_sha256.clone() {
                Some(digest) => digest,
                None => compute_file_hash(payload).await?,
            };
            let payload_size = tokio::fs::metadata(payload).await?.len();
            self.payload_refs.push(ManifestPayload {
                file_name: payload
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("unknown")
                    .to_string(),
                sha256: payload_sha256,
                size: payload_size,
            });
            #[cfg(windows)]
            if is_msi_payload(payload) {
                // `msiexec /a` builds every output path itself and writes
                // through the Win32 MAX_PATH limit. The SDK 28000 Reference
                // paths are ~200 characters, so the transaction staging
                // prefix would push them past 260 and msiexec would fail
                // with the generic 1603 (Error 1304 in its verbose log).
                // Extract into a short temp workspace, then import the tree
                // into staging through the secure root.
                super::msi_stage::extract_msi_into_secure(
                    &self.secure,
                    &package_relative,
                    payload,
                    expected_sha256.as_deref(),
                )
                .await?;
                extracted_any = true;
                continue;
            }
            super::extract_package_secure(
                &package_anchor,
                &payload.clone(),
                super::inner_progress_enabled(),
                expected_sha256.as_deref(),
            )
            .await?;
            extracted_any = true;
        }

        // G-3: Build the staged file list with digests. Only newly extracted
        // payloads contribute files; marker-skipped payloads leave the root
        // untouched. In mixed cache state, newly extracted files are staged
        // while marker-skipped ones are not re-installed (they are already
        // in the root from a previous install). This fixes the bug where
        // `skipped_via_marker` was a package-level boolean that dropped ALL
        // staged files when ANY payload had a valid marker.
        if extracted_any {
            for (relative, size, sha256) in self.secure.collect_files(&package_relative)? {
                files.push(StagedFile {
                    relative,
                    size,
                    sha256,
                });
            }
        }

        self.faults.hit(FaultPoint::AfterPackageStaged)?;
        Ok(StagedPackage {
            package_id: package_id.to_string(),
            files,
            skipped_via_marker,
        })
    }

    /// Plan and execute pruning for a staged package (spec 06 section 1.5):
    /// removal happens in the staging tree only, every removal is journaled
    /// as FileRemoved, and the staged file list is updated so the merge (and
    /// therefore the commit) never sees the pruned bytes.
    pub async fn prune_staged(
        &mut self,
        staged: &mut StagedPackage,
        profile: crate::installer::pruning::PruningProfile,
        context: &crate::installer::pruning::PruningContext,
    ) -> Result<Vec<crate::installer::pruning::PruneAction>> {
        use crate::installer::pruning;

        if staged.files.is_empty() {
            return Ok(Vec::new());
        }
        let staged_dir_name = safe_package_dir_name(&staged.package_id);
        let package_relative = self.tx_relative.join("packages").join(&staged_dir_name);
        let staged_for_plan: Vec<(PathBuf, String, u64, String)> = staged
            .files
            .iter()
            .map(|file| {
                (
                    file.relative.clone(),
                    file.sha256.clone(),
                    file.size,
                    staged.package_id.clone(),
                )
            })
            .collect();
        let actions = pruning::plan_pruning(profile, &staged_for_plan, context)?;
        if actions.is_empty() {
            return Ok(actions);
        }
        let mut executed = Vec::new();
        for action in actions {
            let file_relative = package_relative.join(&action.relative);
            self.secure.remove_file(&file_relative)?;
            self.remove_empty_staging_parents(&package_relative, &action.relative)?;
            self.append_event(
                JournalEventKind::FileRemoved,
                &format!("{} ({})", action.relative.to_string_lossy(), action.rule_id),
                None,
            )?;
            executed.push(action);
        }
        let pruned: std::collections::HashSet<PathBuf> = executed
            .iter()
            .map(|action| action.relative.clone())
            .collect();
        staged.files.retain(|file| !pruned.contains(&file.relative));
        Ok(executed)
    }

    /// Best-effort removal of directories left empty by pruning, walking from
    /// the deepest parent up to the package staging root. Each level is checked
    /// and removed through the secure root.
    fn remove_empty_staging_parents(&self, base: &Path, relative: &Path) -> Result<()> {
        let mut current = relative.parent();
        while let Some(parent) = current {
            if parent.as_os_str().is_empty() {
                break;
            }
            let directory = base.join(parent);
            match self.secure.list_dir(&directory) {
                Ok(entries) if entries.is_empty() => {
                    let _ = self.secure.remove_empty_dir(&directory);
                }
                _ => break,
            }
            current = parent.parent();
        }
        Ok(())
    }

    /// Merge staged packages into one deterministic file list, rejecting
    /// cross-package collisions (same path, different bytes) before anything
    /// is committed.
    pub fn merge(&self, staged: &[StagedPackage]) -> Result<MergedTree> {
        let mut by_path: HashMap<String, MergedFile> = HashMap::new();
        for package in staged {
            for file in &package.files {
                let key = file
                    .relative
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_lowercase();
                let absolute = self
                    .packages_dir
                    .join(safe_package_dir_name(&package.package_id))
                    .join(&file.relative);
                match by_path.get_mut(&key) {
                    Some(existing) => {
                        if existing.sha256 != file.sha256 {
                            return Err(MsvcKitError::Other(format!(
                                "Staged packages conflict on {}: package {:?} produced {} but package {:?} produced {}",
                                key,
                                existing.owners.first().cloned().unwrap_or_default(),
                                existing.sha256,
                                package.package_id,
                                file.sha256
                            )));
                        }
                        if !existing.owners.contains(&package.package_id) {
                            existing.owners.push(package.package_id.clone());
                        }
                    }
                    None => {
                        by_path.insert(
                            key,
                            MergedFile {
                                relative: file.relative.clone(),
                                staging_path: absolute,
                                size: file.size,
                                sha256: file.sha256.clone(),
                                owners: vec![package.package_id.clone()],
                            },
                        );
                    }
                }
            }
        }
        // Deterministic order: sort by lowercase relative path.
        let mut files: Vec<MergedFile> = by_path.into_values().collect();
        files.sort_by(|left, right| {
            left.relative
                .to_string_lossy()
                .to_lowercase()
                .cmp(&right.relative.to_string_lossy().to_lowercase())
        });
        self.faults.hit(FaultPoint::AfterMerge)?;
        Ok(MergedTree { files })
    }

    /// Commit the merged tree to the install root with journal-protected
    /// backup/replace semantics, then write ownership and the installed
    /// manifest.
    pub async fn commit(&mut self, merged: &MergedTree) -> Result<CommittedInstall> {
        // ---- Pre-pass: classify every file before touching the root. ----
        let mut ownership = load_ownership_secure(&self.secure)?;
        let legacy = detect_legacy_ownership(&self.secure)?;
        let legacy_managed = legacy.valid_evidence;
        let ownership_lookup: HashMap<String, OwnershipEntry> = ownership
            .entries
            .iter()
            .map(|entry| (entry.path.clone(), entry.clone()))
            .collect();

        enum Planned {
            Create,
            Skip,
            ReplaceOwned {
                /// Exact backup file name (within the tx backup dir) for the
                /// replaced file; recorded in the journal so recovery restores
                /// the precise file even when two paths share a suffix (P1).
                backup_file_name: String,
                /// Digest observed in the pre-pass; re-verified before write.
                old_hash: String,
            },
        }
        let mut plan: Vec<(MergedFile, Planned)> = Vec::new();
        let mut created = 0usize;
        let mut replaced = 0usize;
        let mut skipped = 0usize;
        let mut conflicts: Vec<String> = Vec::new();

        for file in &merged.files {
            let key = file
                .relative
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase();

            // Classify through the secure root: a reparse point anywhere on
            // the path is refused, and the digest is read through a handle so
            // the classification cannot be redirected by a path swap.
            let existing_hash = match self.secure.classify(&file.relative)? {
                Some(EntryKind::Dir) | Some(EntryKind::Reparse) => {
                    // A directory or symlink stands where the file should be:
                    // refuse rather than fight it.
                    conflicts.push(format!(
                        "{}: a non-file object already occupies the target path",
                        key
                    ));
                    continue;
                }
                Some(EntryKind::File) => {
                    Some(self.secure.hash_file(&file.relative)?.ok_or_else(|| {
                        MsvcKitError::Other(format!(
                            "Target vanished during the pre-pass: {:?}",
                            file.relative
                        ))
                    })?)
                }
                None => None,
            };

            let planned = match existing_hash {
                None => Planned::Create,
                Some(hash) if hash.eq_ignore_ascii_case(&file.sha256) => {
                    // Identical bytes: no write needed.
                    skipped += 1;
                    Planned::Skip
                }
                Some(hash) => {
                    let owned = ownership_lookup
                        .get(&key)
                        .map(|entry| entry.sha256.as_deref() == Some(hash.to_lowercase().as_str()))
                        .unwrap_or(false)
                        // A repair may replace a file this install's manifest
                        // recorded; the old bytes are still backed up.
                        || self
                            .repair_authorized
                            .as_ref()
                            .is_some_and(|paths| paths.contains(&key));
                    if owned {
                        let backup_name = backup_file_name(&key);
                        replaced += 1;
                        Planned::ReplaceOwned {
                            backup_file_name: backup_name,
                            old_hash: hash.clone(),
                        }
                    } else {
                        // A legacy receipt/marker only proves that *some*
                        // msvc-kit install existed; it is not per-file
                        // ownership. Different bytes without a matching
                        // ownership entry must be refused, not replaced.
                        let hint = if legacy_managed {
                            " (a legacy receipt/marker does not authorize replacing this file)"
                        } else {
                            ""
                        };
                        conflicts.push(format!(
                            "{key}: existing file is not owned by msvc-kit and its bytes                              ({hash}) differ from the planned content ({}){hint}",
                            file.sha256
                        ));
                        continue;
                    }
                }
            };
            plan.push((file.clone(), planned));
        }

        if !conflicts.is_empty() {
            return Err(MsvcKitError::Other(format!(
                "Transaction {}: refusing to install over unowned files:\n{}",
                self.tx_id,
                conflicts
                    .iter()
                    .map(|conflict| format!("  - {conflict}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )));
        }

        // ---- Execute pass: journal-protected mutations. ----
        let mut written: Vec<String> = Vec::new();
        for (file, planned) in &plan {
            let key = file
                .relative
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase();
            let journal_path = file.relative.to_string_lossy().replace('\\', "/");
            let staging_relative = file.staging_path.strip_prefix(&self.root).map_err(|_| {
                MsvcKitError::Other(format!(
                    "Staged file outside install root: {:?}",
                    file.staging_path
                ))
            })?;
            match planned {
                Planned::Create => {
                    // Re-verify absence and the directory chain through the
                    // secure root before journaling the decision.
                    self.current_hash(&file.relative, None).await?;
                    self.append_event(
                        JournalEventKind::WillInstall,
                        &journal_path,
                        Some(file.sha256.clone()),
                    )?;
                    self.faults.hit(FaultPoint::BeforeInstall)?;
                    self.current_hash(&file.relative, None).await?;
                    // AfterInstallCheck fires inside the secure copy: the
                    // destination parent handle is already pinned, so the
                    // create cannot be redirected by the injected swap.
                    let faults = self.faults.clone();
                    let hook = move || faults.hit(FaultPoint::AfterInstallCheck);
                    let (installed, object) = self.secure.copy_file_hooked(
                        staging_relative,
                        &file.relative,
                        Some(&hook),
                    )?;
                    if !installed.eq_ignore_ascii_case(&file.sha256) {
                        return Err(MsvcKitError::HashMismatch {
                            file: key.clone(),
                            expected: file.sha256.clone(),
                            actual: installed,
                        });
                    }
                    // The write is anchored, but the transaction must not
                    // record success unless the path still resolves to the
                    // object it wrote.
                    self.secure.verify_visible(&file.relative, object)?;
                    self.faults.hit(FaultPoint::AfterInstall)?;
                    self.append_event(
                        JournalEventKind::InstallDone,
                        &journal_path,
                        Some(file.sha256.clone()),
                    )?;
                    created += 1;
                    written.push(journal_path.clone());
                    self.recreated_keys.insert(key.clone());
                    self.ownership_added.insert(
                        key.clone(),
                        OwnershipEntry {
                            path: key.clone(),
                            sha256: Some(file.sha256.clone()),
                            kind: "file".to_string(),
                            claims: vec![OwnershipClaim {
                                install_id: self.tx_id.clone(),
                                package_ids: file.owners.clone(),
                            }],
                            unresolved: false,
                        },
                    );
                }
                Planned::Skip => {
                    // Bytes already correct: re-verify before recording ownership.
                    self.current_hash(&file.relative, Some(file.sha256.as_str()))
                        .await?;
                    // record ownership only.
                    self.ownership_added.insert(
                        key.clone(),
                        OwnershipEntry {
                            path: key.clone(),
                            sha256: Some(file.sha256.clone()),
                            kind: "file".to_string(),
                            claims: vec![OwnershipClaim {
                                install_id: self.tx_id.clone(),
                                package_ids: file.owners.clone(),
                            }],
                            unresolved: false,
                        },
                    );
                }
                Planned::ReplaceOwned {
                    backup_file_name,
                    old_hash,
                } => {
                    let backup_relative = self.tx_relative.join("backup").join(backup_file_name);
                    // Re-check the target's pre-pass digest through a handle
                    // immediately before the backup rename.
                    self.current_hash(&file.relative, Some(old_hash.as_str()))
                        .await?;
                    self.append_event_with_backup(
                        JournalEventKind::WillBackup,
                        &journal_path,
                        Some(old_hash.clone()),
                        Some(backup_file_name.clone()),
                    )?;
                    self.faults.hit(FaultPoint::BeforeBackup)?;
                    self.current_hash(&file.relative, Some(old_hash.as_str()))
                        .await?;
                    // AfterBackupCheck fires inside the secure rename: both
                    // the source parent and the backup directory handles are
                    // already pinned, so the rename cannot be redirected.
                    let faults = self.faults.clone();
                    let hook = move || faults.hit(FaultPoint::AfterBackupCheck);
                    self.secure.rename_verified_hooked(
                        &file.relative,
                        &backup_relative,
                        Some(old_hash.as_str()),
                        Some(&hook),
                    )?;
                    self.faults.hit(FaultPoint::AfterBackup)?;
                    self.append_event_with_backup(
                        JournalEventKind::BackupDone,
                        &journal_path,
                        Some(old_hash.clone()),
                        Some(backup_file_name.clone()),
                    )?;
                    self.append_event(
                        JournalEventKind::WillInstall,
                        &journal_path,
                        Some(file.sha256.clone()),
                    )?;
                    self.faults.hit(FaultPoint::BeforeInstall)?;
                    // The rename removed the original: re-confirm absence
                    // through the secure root before installing new bytes.
                    self.current_hash(&file.relative, None).await?;
                    let faults = self.faults.clone();
                    let hook = move || faults.hit(FaultPoint::AfterInstallCheck);
                    let (installed, object) = self.secure.copy_file_hooked(
                        staging_relative,
                        &file.relative,
                        Some(&hook),
                    )?;
                    if !installed.eq_ignore_ascii_case(&file.sha256) {
                        return Err(MsvcKitError::HashMismatch {
                            file: key.clone(),
                            expected: file.sha256.clone(),
                            actual: installed,
                        });
                    }
                    self.secure.verify_visible(&file.relative, object)?;
                    self.faults.hit(FaultPoint::AfterInstall)?;
                    self.append_event(
                        JournalEventKind::InstallDone,
                        &journal_path,
                        Some(file.sha256.clone()),
                    )?;
                    written.push(journal_path.clone());
                    self.recreated_keys.insert(key.clone());
                    self.ownership_added.insert(
                        key.clone(),
                        OwnershipEntry {
                            path: key.clone(),
                            sha256: Some(file.sha256.clone()),
                            kind: "file".to_string(),
                            claims: vec![OwnershipClaim {
                                install_id: self.tx_id.clone(),
                                package_ids: file.owners.clone(),
                            }],
                            unresolved: false,
                        },
                    );
                }
            }
        }

        // ---- Ownership index merge (atomic), with its own backup for
        // rollback. ----
        self.faults.hit(FaultPoint::BeforeOwnershipWrite)?;
        let ownership_relative = Path::new(".msvc-kit").join(OWNERSHIP_FILE);
        let ownership_backup_name = backup_file_name(OWNERSHIP_FILE);
        let ownership_backup_relative =
            self.tx_relative.join("backup").join(&ownership_backup_name);
        // Journal the metadata transition: a None hash means "did not exist
        // before this transaction" so rollback removes the file; a digest
        // means "existed" and rollback restores the backup bytes.
        let prior_ownership_hash = match self.secure.read_file(&ownership_relative)? {
            Some(bytes) => {
                let hash = sha256_hex(&bytes);
                self.secure
                    .write_file_atomic(&ownership_backup_relative, &bytes)?;
                Some(hash)
            }
            None => None,
        };
        self.append_event_with_backup(
            JournalEventKind::WillBackup,
            OWNERSHIP_FILE,
            prior_ownership_hash.clone(),
            Some(ownership_backup_name.clone()),
        )?;
        self.append_event_with_backup(
            JournalEventKind::BackupDone,
            OWNERSHIP_FILE,
            prior_ownership_hash,
            Some(ownership_backup_name),
        )?;
        for (key, entry) in &self.ownership_added {
            match ownership
                .entries
                .iter_mut()
                .find(|existing| existing.path == *key)
            {
                Some(existing) => {
                    existing.sha256 = entry.sha256.clone();
                    // Add or update this install's claim. Claims are keyed by
                    // install ID: the same install re-installing a file keeps
                    // one claim (its package attribution may change).
                    let existing_claim = existing
                        .claims
                        .iter_mut()
                        .find(|claim| claim.install_id == self.tx_id);
                    match existing_claim {
                        Some(claim) => {
                            claim.package_ids = entry.claims[0].package_ids.clone();
                        }
                        None => {
                            existing.claims.push(entry.claims[0].clone());
                        }
                    }
                    // A transaction that created or replaced the file wrote
                    // the current bytes and is the authoritative owner of
                    // them; any unknown (migrated) owner's manifest would
                    // record different bytes and its clean would see
                    // `Modified`, so the file is still protected by digest.
                    // A skip leaves pre-existing bytes that may be shared, so
                    // keep the conservative unresolved flag there.
                    if self.recreated_keys.contains(key) {
                        existing.unresolved = false;
                    }
                }
                None => ownership.entries.push(entry.clone()),
            }
        }
        ownership
            .entries
            .sort_by(|left, right| left.path.cmp(&right.path));
        let ownership_bytes = serde_json::to_vec_pretty(&ownership)?;
        self.secure
            .write_file_atomic(&ownership_relative, &ownership_bytes)?;

        // ---- Installed manifest (atomic). ----
        self.faults.hit(FaultPoint::BeforeInstalledManifestWrite)?;
        // Full selection inventory: every file this transaction verified
        // (created, replaced or already identical) is recorded, so the
        // manifest is the MSI File-table equivalent for scoped verify,
        // uninstall and repair.
        let manifest = InstalledManifest {
            schema: INSTALLED_MANIFEST_SCHEMA.to_string(),
            install_id: self.tx_id.clone(),
            files: plan
                .iter()
                .map(|(file, _)| InstalledFileEntry {
                    path: file.relative.to_string_lossy().replace('\\', "/"),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    owners: file.owners.clone(),
                    kind: "file".to_string(),
                })
                .collect(),
            selection: self.selection.clone(),
            payloads: self.payload_refs.clone(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let manifests_relative = Path::new(".msvc-kit").join(INSTALLED_MANIFESTS_DIR);
        self.secure.ensure_dir(&manifests_relative)?;
        let manifest_relative = manifests_relative.join(format!("{}.json", self.tx_id));
        self.secure
            .write_file_atomic(&manifest_relative, &manifest_bytes)?;

        // ---- Committed marker. ----
        self.faults.hit(FaultPoint::BeforeCommittedMarker)?;
        self.append_event(JournalEventKind::Committed, "", None)?;
        self.faults.hit(FaultPoint::AfterCommittedMarker)?;

        // ---- Cleanup: backups and staged packages are no longer needed
        // after a clean commit. Leaving the staging tree behind would grow
        // the root on every update and could leak into a published bundle.
        self.faults.hit(FaultPoint::BeforeCleanup)?;
        let _ = self.secure.remove_dir_all(&self.tx_relative.join("backup"));
        let _ = self
            .secure
            .remove_dir_all(&self.tx_relative.join("packages"));

        // The commit is durable; this transaction will not touch the root
        // again, so release the same-process writer slot now.
        self.release_active_slot();
        Ok(CommittedInstall {
            transaction_id: self.tx_id.clone(),
            created,
            replaced,
            skipped,
            written,
        })
    }

    /// Remove this transaction from the same-process active-root registry.
    fn release_active_slot(&self) {
        let canonical = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        if let Ok(mut active) = active_tx_roots().lock() {
            active.remove(&canonical);
        }
    }

    /// Roll back using the journal (best effort, spec 05 §8.2). Consumes the
    /// transaction; on failure the transaction is marked needs_recovery.
    pub async fn rollback(mut self, reason: &str) -> Result<()> {
        match self.rollback_inner().await {
            Ok(()) => {
                // P2 (v3): the RolledBack journal event is the durable proof
                // that the root was restored. If it cannot be written, the
                // rollback did not complete and must not be reported as a
                // success; keep the transaction in needs_recovery instead.
                if let Err(error) = self.append_event(JournalEventKind::RolledBack, reason, None) {
                    let _ = self.mark_needs_recovery(&error.to_string());
                    return Err(error);
                }
                self.release_active_slot();
                Ok(())
            }
            Err(error) => {
                if let Err(marker_error) = self.mark_needs_recovery(&error.to_string()) {
                    return Err(MsvcKitError::Other(format!(
                        "{error} (recording needs_recovery also failed: {marker_error})"
                    )));
                }
                Err(error)
            }
        }
    }

    /// Rollback and recovery can run in a later process, long after the crash,
    /// so the install root may have changed in the meantime. Re-validate the
    /// transaction workspace through the secure root before reading or
    /// mutating anything.
    fn check_workspace_safety(&self) -> Result<()> {
        self.secure.classify(&self.tx_relative)?;
        self.secure.classify(&self.journal_relative)?;
        self.secure.classify(&self.tx_relative.join("backup"))?;
        Ok(())
    }

    /// Resolve a backup file through the secure root. A reparse point at the
    /// resolved path is refused.
    fn resolve_backup_relative(&self, key: &str, precise: Option<&str>) -> Result<PathBuf> {
        resolve_backup_relative(&self.secure, &self.tx_relative.join("backup"), key, precise)
    }

    async fn rollback_inner(&mut self) -> Result<()> {
        // Never read the journal or restore files through a reparse point
        // planted under the install root after the crash.
        self.check_workspace_safety()?;

        let events = read_journal_events_secure(&self.secure, &self.journal_relative)?;

        // Group events per path (chronological). For each path, the journal
        // tells us whether the original bytes were backed up (WillBackup/
        // BackupDone carrying the old digest) and what digest we installed
        // (WillInstall/InstallDone carrying the new digest).
        #[derive(Default)]
        struct PathPlan {
            old_hash: Option<String>,
            new_hash: Option<String>,
            backup_done: bool,
            /// Precise backup file name (within the backup dir) recorded for
            /// this path, when known (P1: distinguishes `a/b` from `a__b`).
            backup_name: Option<String>,
        }
        let mut per_path: HashMap<String, PathPlan> = HashMap::new();
        for event in &events {
            if event.path.is_empty() {
                continue;
            }
            let plan = per_path.entry(event.path.clone()).or_default();
            match event.kind {
                JournalEventKind::WillBackup => {
                    plan.old_hash = event.hash.clone();
                    if let Some(name) = &event.backup_name {
                        plan.backup_name = Some(name.clone());
                    }
                }
                JournalEventKind::BackupDone => {
                    plan.old_hash = event.hash.clone();
                    plan.backup_done = true;
                    if let Some(name) = &event.backup_name {
                        plan.backup_name = Some(name.clone());
                    }
                }
                JournalEventKind::WillInstall | JournalEventKind::InstallDone => {
                    plan.new_hash = event.hash.clone()
                }
                _ => {}
            }
        }

        for (path, plan) in per_path {
            let is_metadata = path == OWNERSHIP_FILE;
            let target_relative = if is_metadata {
                Path::new(".msvc-kit").join(OWNERSHIP_FILE)
            } else {
                PathBuf::from(&path)
            };

            if is_metadata {
                // Ownership index: a None old hash means the index did not
                // exist before this transaction; a digest means the backup
                // holds the previous index bytes.
                match (&plan.old_hash, plan.backup_done) {
                    (None, _) => {
                        // NotFound is the desired end state; any other failure
                        // means the original "no index" state was not restored
                        // and must fail closed.
                        self.secure.remove_file(&target_relative)?;
                    }
                    (Some(_), true) => {
                        let backup =
                            self.resolve_backup_relative(&path, plan.backup_name.as_deref())?;
                        let bytes = self.secure.read_file(&backup)?.ok_or_else(|| {
                            MsvcKitError::Other(format!(
                                "Missing ownership backup for rollback: {:?}",
                                backup
                            ))
                        })?;
                        self.secure.write_file_atomic(&target_relative, &bytes)?;
                    }
                    (Some(_), false) => {}
                }
                continue;
            }

            match (&plan.old_hash, &plan.new_hash) {
                // Created: remove it only if it still matches our bytes.
                (None, Some(new_hash)) => {
                    // A hash read failure is NOT proof that the file is absent
                    // or foreign; propagate it so the transaction stays in
                    // needs_recovery instead of being recorded as a clean
                    // rollback with an unverified file left behind.
                    let target_missing = match self.secure.classify(&target_relative)? {
                        None => true,
                        Some(EntryKind::File) => false,
                        Some(_) => return Err(rollback_conflict(
                            &path,
                            "the path is no longer a regular file installed by this transaction",
                        )),
                    };
                    if target_missing {
                        // Already absent: the desired end state.
                        continue;
                    }
                    let actual = self
                        .secure
                        .hash_file(&target_relative)?
                        .ok_or_else(|| rollback_conflict(&path, "the installed file vanished"))?;
                    if !actual.eq_ignore_ascii_case(new_hash) {
                        // Someone modified the file after the failure. It is
                        // no longer ours to delete, and the original "absent"
                        // state cannot be restored without destroying their
                        // bytes: manual resolution required.
                        return Err(rollback_conflict(
                            &path,
                            &format!(
                                "the installed file was modified after the transaction failed \
                                 (expected {new_hash}, found {actual}); refusing to delete bytes \
                                 this transaction does not own"
                            ),
                        ));
                    }
                    self.secure.remove_file(&target_relative)?;
                }
                // Replaced: restore the backup. If the target no longer
                // matches our installed digest, a third party wrote to the
                // path after the failure; refuse to guess and let the caller
                // mark the transaction needs_recovery.
                (Some(_), Some(new_hash)) => {
                    let backup =
                        self.resolve_backup_relative(&path, plan.backup_name.as_deref())?;
                    let target_missing = match self.secure.classify(&target_relative)? {
                        None => true,
                        Some(EntryKind::File) => false,
                        Some(_) => {
                            return Err(rollback_conflict(
                                &path,
                                "the target path is no longer a regular file",
                            ))
                        }
                    };
                    if target_missing {
                        self.secure.rename_verified(&backup, &target_relative)?;
                    } else {
                        let actual = self
                            .secure
                            .hash_file(&target_relative)?
                            .ok_or_else(|| rollback_conflict(&path, "the target vanished"))?;
                        if actual.eq_ignore_ascii_case(plan.old_hash.as_deref().unwrap_or_default())
                        {
                            // Already restored by a previous replay: this is
                            // the desired end state. Drop any leftover backup
                            // so repeated recovery converges instead of
                            // demanding the new hash again.
                            let _ = self.secure.remove_file(&backup);
                            continue;
                        }
                        if !actual.eq_ignore_ascii_case(new_hash) {
                            return Err(rollback_conflict(
                                &path,
                                &format!(
                                    "the file no longer matches the installed digest {new_hash} \
                                     and the original bytes are in the transaction backup"
                                ),
                            ));
                        }
                        let bytes = self.secure.read_file(&backup)?.ok_or_else(|| {
                            MsvcKitError::Other(format!(
                                "Missing transaction backup for rollback: {:?}",
                                backup
                            ))
                        })?;
                        self.secure.write_file_atomic(&target_relative, &bytes)?;
                        self.secure.remove_file(&backup)?;
                    }
                }
                // Backup intent without an install event: the rename either
                // never completed (target still holds the original bytes) or
                // completed with its BackupDone event lost (target is absent
                // and the backup must be restored).
                (Some(old_hash), None) => {
                    let target_missing = match self.secure.classify(&target_relative)? {
                        None => true,
                        Some(EntryKind::File) => false,
                        Some(_) => {
                            return Err(rollback_conflict(
                                &path,
                                "the target path is no longer a regular file",
                            ))
                        }
                    };
                    if target_missing {
                        let backup =
                            self.resolve_backup_relative(&path, plan.backup_name.as_deref())?;
                        self.secure.rename_verified(&backup, &target_relative)?;
                    } else {
                        let actual = self
                            .secure
                            .hash_file(&target_relative)?
                            .ok_or_else(|| rollback_conflict(&path, "the target vanished"))?;
                        if !actual.eq_ignore_ascii_case(old_hash) {
                            return Err(rollback_conflict(
                                &path,
                                &format!(
                                    "the target no longer holds the original digest {old_hash} \
                                     and the backup was not installed"
                                ),
                            ));
                        }
                    }
                }
                (None, None) => {}
            }
        }

        // The installed manifest of a rolled-back transaction is void.
        let manifest_relative = Path::new(".msvc-kit")
            .join(INSTALLED_MANIFESTS_DIR)
            .join(format!("{}.json", self.tx_id));
        self.secure.remove_file(&manifest_relative)?;
        Ok(())
    }

    fn mark_needs_recovery(&mut self, reason: &str) -> Result<()> {
        let marker_relative = self.tx_relative.join(NEEDS_RECOVERY_FILE);
        let marker = serde_json::json!({
            "schema": TRANSACTION_JOURNAL_SCHEMA,
            "transaction_id": self.tx_id,
            "state": "needs_recovery",
            "reason": reason,
            "recorded_at": chrono::Utc::now(),
        });
        self.secure.write_file_atomic(
            &marker_relative,
            serde_json::to_vec_pretty(&marker)?.as_slice(),
        )
    }
}

/// Error for a rollback that cannot restore the pre-transaction state without
/// guessing: the path was modified by a third party or no longer exists in a
/// shape the journal can account for.
fn rollback_conflict(path: &str, detail: &str) -> MsvcKitError {
    MsvcKitError::Other(format!(
        "Rollback conflict for {path}: {detail}; manual resolution required"
    ))
}

/// Whether the journal already carries a Committed event (the point of no
/// return for rollback decisions).
pub fn journal_has_committed(journal: &Path) -> bool {
    read_journal_events(journal)
        .map(|events| {
            events
                .iter()
                .any(|event| event.kind == JournalEventKind::Committed)
        })
        .unwrap_or(false)
}

fn state_for_event(kind: JournalEventKind) -> TransactionState {
    match kind {
        JournalEventKind::WillBackup | JournalEventKind::BackupDone => TransactionState::Committing,
        JournalEventKind::WillInstall
        | JournalEventKind::InstallDone
        | JournalEventKind::FileRemoved => TransactionState::Committing,
        JournalEventKind::ReceiptCommitted => TransactionState::Committing,
        JournalEventKind::Committed => TransactionState::Committed,
        JournalEventKind::RolledBack => TransactionState::RolledBack,
    }
}

fn read_journal_events(journal: &Path) -> Result<Vec<JournalEvent>> {
    let content = std::fs::read_to_string(journal)?;
    parse_journal_events(&content)
}

/// Read a journal through the secure root (never following a reparse point on
/// the journal path).
fn read_journal_events_secure(
    secure: &SecureRoot,
    journal_relative: &Path,
) -> Result<Vec<JournalEvent>> {
    let bytes = secure
        .read_file(journal_relative)?
        .ok_or_else(|| missing_journal(journal_relative))?;
    let content = String::from_utf8(bytes)
        .map_err(|error| MsvcKitError::Other(format!("Journal is not valid UTF-8: {error}")))?;
    parse_journal_events(&content)
}

fn missing_journal(path: &Path) -> MsvcKitError {
    MsvcKitError::Other(format!("Transaction journal is missing: {:?}", path))
}

fn parse_journal_events(content: &str) -> Result<Vec<JournalEvent>> {
    let mut events = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: JournalLine = serde_json::from_str(line)?;
        if parsed.line_type == "event" {
            if let (Some(sequence), Some(kind), Some(path), Some(recorded_at)) = (
                parsed.sequence,
                parsed.kind,
                parsed.path.clone(),
                parsed.recorded_at,
            ) {
                events.push(JournalEvent {
                    sequence,
                    kind,
                    path,
                    hash: parsed.hash,
                    backup_name: parsed.backup_name,
                    recorded_at,
                });
            }
        }
    }
    Ok(events)
}

/// Resolve the backup file for `key` (a root-relative install path) within a
/// transaction's backup dir, through the secure root.
///
/// When the journal recorded an exact backup name (`precise`), that name is
/// used directly — two distinct paths that sanitize to the same suffix (P1:
/// `a/b` vs `a__b`) therefore always recover the correct file. When no name
/// was recorded (a pre-fix journal from an in-flight transaction), fall back
/// to the legacy suffix scan so recovery stays possible.
fn resolve_backup_relative(
    secure: &SecureRoot,
    backup_dir: &Path,
    key: &str,
    precise: Option<&str>,
) -> Result<PathBuf> {
    if let Some(name) = precise {
        let candidate = backup_dir.join(name);
        if secure.classify(&candidate)?.is_some() {
            return Ok(candidate);
        }
    }
    find_backup_relative(secure, backup_dir, key)
}

/// Legacy backup lookup: suffix-match `key` against backup file names. Kept
/// for journals written before the precise backup-name field existed; it is
/// ambiguous when two paths collapse onto one suffix, which is why new
/// journals carry an exact name and callers use [`resolve_backup_relative`].
fn find_backup_relative(secure: &SecureRoot, backup_dir: &Path, key: &str) -> Result<PathBuf> {
    let suffix = format!(
        "__{}",
        key.replace("/", "__")
            .replace(std::path::MAIN_SEPARATOR_STR, "__")
    );
    let mut best: Option<PathBuf> = None;
    for (name, kind) in secure.list_dir(backup_dir)? {
        if kind != EntryKind::File {
            continue;
        }
        if name.to_string_lossy().ends_with(&suffix) {
            best = Some(backup_dir.join(&name));
        }
    }
    best.ok_or_else(|| {
        MsvcKitError::Other(format!(
            "No backup found for {key:?} in {}",
            backup_dir.display()
        ))
    })
}

/// Resolve any unfinished transactions under `root` (idempotent).
///
/// - Transactions with no committed/rolled-back terminal event and no
///   executed install/backup actions: staging is safe to clean.
/// - Transactions with executed actions: rolled back (restore backups /
///   remove installed files that still match our digests).
/// - Committed transactions: only the backup directory is cleaned.
/// - Needs-recovery transactions: reported, never touched (until their
///   marker is removed by an explicit user decision).
pub async fn recover_pending(root: &Path) -> Result<RecoveryReport> {
    let mut report = RecoveryReport::default();
    // A root that does not exist yet has nothing to recover.
    let Some(secure) = open_existing_root(root)? else {
        return Ok(report);
    };
    // Serialize recovery with installers on the same root. This is a
    // separate short-lived acquisition; callers must not hold a Transaction
    // for the same root while calling this.
    let _root_lock = crate::toolchain_lock::lock_installation_secure(root, &secure)?;
    let transactions_relative = Path::new(".msvc-kit").join(TRANSACTIONS_DIR);
    let entries = match secure.classify(&transactions_relative)? {
        None => return Ok(report),
        Some(EntryKind::Dir) => secure.list_dir(&transactions_relative)?,
        Some(_) => {
            return Err(MsvcKitError::Other(format!(
                "Transactions path is not a directory: {:?}",
                transactions_relative
            )))
        }
    };
    for (name, kind) in entries {
        let tx_id = name.to_string_lossy().into_owned();
        let tx_relative = transactions_relative.join(&name);
        // The transaction workspace is part of the install boundary; refuse
        // to enumerate or clean an entry that is not a real directory (a
        // junction planted after the crash).
        if kind != EntryKind::Dir {
            return Err(MsvcKitError::Other(format!(
                "Refusing non-directory transaction entry: {:?}",
                tx_relative
            )));
        }
        report.transactions_examined += 1;
        let journal_relative = tx_relative.join(JOURNAL_FILE);
        let marker_relative = tx_relative.join(NEEDS_RECOVERY_FILE);
        if secure.classify(&marker_relative)?.is_some() {
            report.needs_recovery.push(tx_id);
            continue;
        }
        if secure.classify(&journal_relative)?.is_none() {
            // No journal: nothing was decided; safe to clean staging.
            let _ = secure.remove_dir_all(&tx_relative);
            report.cleaned_staging.push(tx_id);
            continue;
        }
        let events = read_journal_events_secure(&secure, &journal_relative)?;
        let committed = events
            .iter()
            .any(|event| event.kind == JournalEventKind::Committed);
        let rolled_back = events
            .iter()
            .any(|event| event.kind == JournalEventKind::RolledBack);
        let executed = events.iter().any(|event| {
            matches!(
                event.kind,
                JournalEventKind::WillInstall
                    | JournalEventKind::InstallDone
                    | JournalEventKind::WillBackup
                    | JournalEventKind::BackupDone
            )
        });

        if committed {
            // Only the backup directory may be cleaned.
            let backup_relative = tx_relative.join("backup");
            if secure.classify(&backup_relative)? == Some(EntryKind::Dir) {
                let _ = secure.remove_dir_all(&backup_relative);
            }
            report.cleaned_backups.push(tx_id);
            continue;
        }
        if rolled_back {
            // Already rolled back: clean staging.
            let _ = secure.remove_dir_all(&tx_relative);
            report.cleaned_staging.push(tx_id);
            continue;
        }
        if !executed {
            // Nothing reached the root: staging-only cleanup.
            let _ = secure.remove_dir_all(&tx_relative);
            report.cleaned_staging.push(tx_id);
            continue;
        }
        // Actions reached the root: roll back via the journal. Each
        // transaction gets its own handle anchored at the same root.
        let tx_secure = SecureRoot::open(root)?;
        let tx_dir = root.join(&tx_relative);
        let mut tx = Transaction {
            root: root.to_path_buf(),
            tx_id: tx_id.clone(),
            tx_dir: tx_dir.clone(),
            packages_dir: tx_dir.join("packages"),
            journal_path: tx_dir.join(JOURNAL_FILE),
            secure: tx_secure,
            tx_relative: tx_relative.clone(),
            journal_relative: journal_relative.clone(),
            seq: events.last().map(|event| event.sequence).unwrap_or(0),
            state: TransactionState::Committing,
            faults: FaultHook::none(),
            ownership_added: HashMap::new(),
            recreated_keys: HashSet::new(),
            // recover_pending already holds the root lock for this root.
            _root_lock: None,
            selection: None,
            payload_refs: Vec::new(),
            repair_authorized: None,
        };
        match tx.rollback_inner().await {
            Ok(()) => {
                // Only report a clean rollback once the journal records it;
                // otherwise leave the transaction for the next recovery run
                // (with its data intact).
                match tx.append_event(JournalEventKind::RolledBack, "recovery", None) {
                    Ok(()) => {
                        let _ = tx.secure.remove_dir_all(&tx_relative);
                        report.rolled_back.push(tx_id);
                    }
                    Err(error) => {
                        let _ = tx.mark_needs_recovery(&error.to_string());
                        report.needs_recovery.push(tx_id);
                    }
                }
            }
            Err(error) => {
                let _ = tx.mark_needs_recovery(&error.to_string());
                report.needs_recovery.push(tx_id);
            }
        }
    }
    Ok(report)
}
