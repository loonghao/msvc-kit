//! Content-addressed blob cache (spec 06 §2).
//!
//! Blobs are keyed by `sha256:<lowercase-64-hex>` and stored as
//! `blobs/sha256/<2-hex>/<full-sha256>` under the cache root. Publication is
//! atomic (streamed to `partial/<digest>.part`, fsynced, then renamed into
//! place), so a concurrent reader never observes a half-written blob and two
//! publishers of the same content converge on one file. Corruption found
//! during verification quarantines the blob instead of serving it (I-007),
//! and a mark-and-sweep GC with dry-run support never deletes pinned or
//! referenced blobs.
//!
//! The store coexists with the per-version download layout: existing
//! downloads are imported in place (re-runnable), and the downloader keeps
//! writing there for compatibility; the CAS is the deduplication and
//! integrity layer on top.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::downloader::hash::compute_file_hash;
use crate::error::{MsvcKitError, Result};
use crate::installer::secure_fs::{EntryKind, SecureRoot, VerifiedRemoval};
use crate::storage::atomic_write;

pub(crate) const BLOBS_DIR: &str = "blobs/sha256";

/// Monotonic suffix so concurrent imports never share a partial file.
static PARTIAL_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const PARTIAL_DIR: &str = "partial";
const QUARANTINE_DIR: &str = "quarantine";
const INDEX_FILE: &str = "cache.redb";
const PINS_FILE: &str = "pins.json";
const SOURCE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("blob_sources");

/// One source location a blob was imported from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobSourceRef {
    /// Absolute path of the source file at import time.
    pub path: PathBuf,
    pub size: u64,
    /// When the reference was recorded (RFC 3339).
    pub recorded_at: String,
}

/// A pinned blob: referenced by an active install, plan or lock. Pinned
/// blobs are never swept (spec 06 §2.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BlobPins {
    /// Blobs referenced by an active transaction/plan/lock, by digest.
    pub pinned: std::collections::BTreeSet<String>,
    /// Minimum age (seconds) a blob must have before GC may sweep it.
    pub min_age_seconds: u64,
}

/// The content-addressed blob store.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
    /// Handle-anchored view of `root`. Every traversal and deletion in the
    /// store is relative to these handles, so a symlink or junction planted in
    /// the blob tree can never redirect an operation outside the cache root.
    secure: Arc<SecureRoot>,
    db: Arc<Database>,
}

impl BlobStore {
    /// Open (or create) the store under `root` (e.g. the configured cache
    /// directory). Layout: `blobs/sha256/<xx>/`, `partial/`, `quarantine/`,
    /// `cache.redb`, `pins.json`.
    ///
    /// Fails closed when the cache root or any store directory component is a
    /// reparse point: the store refuses to adopt an anchored tree it cannot
    /// prove stays inside the root.
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let secure = Arc::new(SecureRoot::open(root)?);
        // Create (or verify) each store directory through no-follow handles.
        // `ensure_dir` refuses a component that is a reparse point, so a
        // planted `blobs` or `blobs/sha256` link is rejected here instead of
        // being followed by later enumeration/deletion.
        secure.ensure_dir(Path::new(BLOBS_DIR))?;
        secure.ensure_dir(Path::new(PARTIAL_DIR))?;
        secure.ensure_dir(Path::new(QUARANTINE_DIR))?;
        let db_path = root.join(INDEX_FILE);
        let db = if db_path.exists() {
            Database::builder()
                .open(&db_path)
                .map_err(|error| MsvcKitError::Database(error.to_string()))
        } else {
            Database::builder()
                .create(&db_path)
                .map_err(|error| MsvcKitError::Database(error.to_string()))
        }
        .or_else(|_| {
            // A corrupted index never loses blobs: rename it aside and
            // start fresh; imports re-register sources on the next run.
            let backup = root.join(format!("{INDEX_FILE}.bak"));
            let _ = std::fs::rename(&db_path, &backup);
            Database::builder()
                .open(&db_path)
                .map_err(|error| MsvcKitError::Database(error.to_string()))
        })?;
        {
            let tx = db
                .begin_write()
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            tx.open_table(SOURCE_TABLE)
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            tx.commit()
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            secure,
            db: Arc::new(db),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Digest validation for user-supplied keys.
    pub fn validate_digest(digest: &str) -> Result<String> {
        let lower = digest
            .trim()
            .trim_start_matches("sha256:")
            .to_ascii_lowercase();
        if lower.len() != 64 || !lower.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(MsvcKitError::Config(format!(
                "Invalid blob digest {digest:?}; expected 64 hex characters"
            )));
        }
        Ok(lower)
    }

    pub fn blob_path(&self, digest: &str) -> PathBuf {
        let digest = digest.to_ascii_lowercase();
        self.root.join(BLOBS_DIR).join(&digest[..2]).join(&digest)
    }

    /// Whether the blob file exists (not necessarily verified).
    pub fn contains_blob(&self, digest: &str) -> bool {
        self.blob_path(digest).is_file()
    }

    /// Read the source references recorded for a digest.
    pub async fn sources(&self, digest: &str) -> Result<Vec<BlobSourceRef>> {
        let key = Self::validate_digest(digest)?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<BlobSourceRef>> {
            let tx = db
                .begin_read()
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            let table = tx
                .open_table(SOURCE_TABLE)
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            let Some(value) = table
                .get(key.as_str())
                .map_err(|error| MsvcKitError::Database(error.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let refs: Vec<BlobSourceRef> =
                bincode::serde::decode_from_slice(value.value(), bincode::config::standard())
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?
                    .0;
            Ok(refs)
        })
        .await
        .map_err(|error| MsvcKitError::Database(error.to_string()))?
    }

    async fn record_source(&self, digest: &str, source: BlobSourceRef) -> Result<()> {
        let key = Self::validate_digest(digest)?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let tx = db
                .begin_write()
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            {
                let mut table = tx
                    .open_table(SOURCE_TABLE)
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                let refs: Vec<BlobSourceRef> = match table
                    .get(key.as_str())
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?
                {
                    Some(value) => {
                        bincode::serde::decode_from_slice(
                            value.value(),
                            bincode::config::standard(),
                        )
                        .map_err(|error| MsvcKitError::Database(error.to_string()))?
                        .0
                    }
                    None => Vec::new(),
                };
                if !refs.iter().any(|reference| reference.path == source.path) {
                    let mut updated = refs;
                    updated.push(source);
                    let bytes =
                        bincode::serde::encode_to_vec(&updated, bincode::config::standard())
                            .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                    table
                        .insert(key.as_str(), bytes.as_slice())
                        .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|error| MsvcKitError::Database(error.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|error| MsvcKitError::Database(error.to_string()))?
    }

    /// Import a file into the store: hash it, and if a blob with that digest
    /// is absent, publish it atomically (stream to a `.part`, fsync, rename
    /// into place). Re-runnable: importing the same file twice reports
    /// `AlreadyPresent` and never rewrites the blob.
    pub async fn import_file(&self, path: &Path) -> Result<ImportOutcome> {
        let digest = compute_file_hash(path).await?;
        let size = tokio::fs::metadata(path).await?.len();
        let blob = self.blob_path(&digest);
        // An existing blob is trusted only if its bytes still hash to the
        // digest; a corrupted/mismatched blob is quarantined and republished
        // instead of being reported AlreadyPresent.
        if blob.is_file() {
            let existing = compute_file_hash(&blob).await?;
            if existing.eq_ignore_ascii_case(&digest) {
                self.record_source(
                    &digest,
                    BlobSourceRef {
                        path: path.to_path_buf(),
                        size,
                        recorded_at: chrono::Utc::now().to_rfc3339(),
                    },
                )
                .await?;
                return Ok(ImportOutcome::AlreadyPresent { digest, size });
            }
            let _ = self.verify_blob(&digest).await?;
        }

        // Each import streams to its own exclusive temp file so concurrent
        // imports of the same digest never share a partial. After copying we
        // re-hash the bytes we actually wrote and only publish on a match, so
        // a source mutated mid-copy can never be published under a stale
        // digest.
        let partial = self.root.join(PARTIAL_DIR).join(format!(
            "{digest}.{}-{}.part",
            std::process::id(),
            PARTIAL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if let Some(parent) = partial.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::copy(path, &partial)
            .await
            .map_err(|error| MsvcKitError::Other(format!("copy to partial failed: {error}")))?;
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .await?
            .sync_all()
            .await
            .map_err(|error| MsvcKitError::Other(format!("partial sync failed: {error}")))?;
        let written = compute_file_hash(&partial).await?;
        if !written.eq_ignore_ascii_case(&digest) {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(MsvcKitError::Other(format!(
                "Refusing to publish {digest}: source changed during import (got {written})"
            )));
        }
        if let Some(parent) = blob.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::rename(&partial, &blob).await.is_err() {
            let _ = tokio::fs::remove_file(&partial).await;
            // A concurrent publisher may have won the race; accept it only if
            // the published bytes verify.
            let published = if blob.is_file() {
                compute_file_hash(&blob).await?
            } else {
                String::new()
            };
            if !published.eq_ignore_ascii_case(&digest) {
                return Err(MsvcKitError::Other(format!(
                    "Failed to publish blob {digest}: concurrent publication conflicted"
                )));
            }
        }
        self.record_source(
            &digest,
            BlobSourceRef {
                path: path.to_path_buf(),
                size,
                recorded_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .await?;
        Ok(ImportOutcome::Imported { digest, size })
    }

    /// Re-hash a blob and quarantine it when the bytes no longer match the
    /// digest (spec I-007: corrupt content is never served). Returns whether
    /// the blob is intact afterwards.
    pub async fn verify_blob(&self, digest: &str) -> Result<bool> {
        let key = Self::validate_digest(digest)?;
        let blob = self.blob_path(&key);
        if !blob.is_file() {
            return Ok(false);
        }
        let actual = compute_file_hash(&blob).await?;
        if actual.eq_ignore_ascii_case(&key) {
            return Ok(true);
        }
        let quarantine = self.root.join(QUARANTINE_DIR).join(format!(
            "{}-{}",
            &key[..12],
            chrono::Utc::now().timestamp()
        ));
        tokio::fs::rename(&blob, &quarantine).await?;
        tracing::warn!(
            "Blob {} failed verification (found {}); quarantined to {}",
            key,
            actual,
            quarantine.display()
        );
        Ok(false)
    }

    /// Load the pins document, or defaults.
    /// Load the pins document. Fail-closed (G-2): if pins.json exists but
    /// is corrupt, this returns an error rather than silently treating all
    /// pins as absent (which would let GC sweep pinned blobs).
    pub fn pins(&self) -> Result<BlobPins> {
        let path = self.root.join(PINS_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                MsvcKitError::Database(format!(
                    "pins.json is corrupt ({}): {} - refusing to GC without valid pins",
                    path.display(),
                    error
                ))
            }),
            Err(ref io_error) if io_error.kind() == std::io::ErrorKind::NotFound => {
                Ok(BlobPins::default())
            }
            Err(error) => Err(MsvcKitError::Io(error)),
        }
    }

    /// Persist the pins document.
    pub fn save_pins(&self, pins: &BlobPins) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(pins)?;
        atomic_write(&self.root.join(PINS_FILE), &bytes)
    }

    /// Register a pin for a digest (active install/plan/lock reference).
    pub fn pin(&self, digest: &str) -> Result<()> {
        let key = Self::validate_digest(digest)?;
        let mut pins = self.pins()?;
        pins.pinned.insert(key);
        self.save_pins(&pins)
    }

    /// Enumerate all blob digests present in the store. Traversal is
    /// handle-relative and never follows a reparse point.
    pub fn list_blobs(&self) -> Result<Vec<(String, u64)>> {
        list_blobs_secure(&self.secure)
    }

    /// Mark-and-sweep garbage collection (spec 06 §2.6). Dry run reports
    /// what would be removed without touching anything. Never follows
    /// symlinks or junctions out of the cache root and never sweeps pinned
    /// blobs.
    pub async fn gc(&self, dry_run: bool) -> Result<GcReport> {
        self.gc_hooked(dry_run, &GcFaultHook::none()).await
    }

    /// Like [`Self::gc`] with a test-only fault hook at the deletion boundary.
    /// Hidden from the generated docs: this is not a supported public API.
    #[doc(hidden)]
    pub async fn gc_hooked(&self, dry_run: bool, faults: &GcFaultHook) -> Result<GcReport> {
        let secure = self.secure.clone();
        let db = self.db.clone();
        let hook = faults.before_delete.clone();
        tokio::task::spawn_blocking(move || gc_sync(&secure, &db, dry_run, hook))
            .await
            .map_err(|error| MsvcKitError::Database(error.to_string()))?
    }
}

/// Test-only fault injection for the CAS sweep.
///
/// Registers a deterministic side effect immediately before the
/// identity-checked blob deletion. Returning `Err` aborts that deletion, so a
/// cleanup failure can be reproduced without timing assumptions. Production
/// code uses [`GcFaultHook::none`].
#[derive(Clone, Default)]
pub struct GcFaultHook {
    before_delete: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
}

impl std::fmt::Debug for GcFaultHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcFaultHook")
            .field("has_before_delete", &self.before_delete.is_some())
            .finish()
    }
}

impl GcFaultHook {
    pub fn none() -> Self {
        Self::default()
    }

    /// Runs immediately before each identity-checked blob deletion. Returning
    /// `Err` aborts that deletion as an operational failure. Test-only.
    #[doc(hidden)]
    pub fn before_delete(action: impl Fn() -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            before_delete: Some(Arc::new(action)),
        }
    }
}

/// Result of an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported { digest: String, size: u64 },
    AlreadyPresent { digest: String, size: u64 },
}

/// GC summary (spec 06 §2.6).
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    /// (digest, size) removed — or that would be removed in dry-run.
    pub swept: Vec<(String, u64)>,
    /// Blobs kept because they are younger than the retention window.
    pub retained_young: Vec<(String, u64)>,
    pub needs_recovery: Vec<String>,
    pub errors: Vec<String>,
}

/// Synchronous mark-and-sweep body (runs on the blocking pool).
///
/// Every path operation is relative to the store's opened directory handles:
/// enumeration uses [`SecureRoot::list_dir`] (no-follow), the candidate's
/// size/digest/mtime are read from one opened handle, and the deletion is
/// identity-checked against that same handle. A static reparse point anywhere
/// in `blobs/sha256/...` therefore cannot redirect the sweep, and a
/// replace-after-check race surfaces as `Substituted`/`NotRegular` instead of
/// deleting the replacement.
fn gc_sync(
    secure: &SecureRoot,
    db: &Database,
    dry_run: bool,
    hook: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
) -> Result<GcReport> {
    // Fail closed: a corrupt/unreadable pins.json must abort GC in both
    // dry-run and apply modes. Treating it as "no pins" would sweep blobs
    // that are still referenced by an install/plan/lock.
    let pins: BlobPins = match secure.read_file(Path::new(PINS_FILE))? {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            MsvcKitError::Database(format!(
                "pins.json is corrupt ({}): {} - refusing to GC",
                secure.path().join(PINS_FILE).display(),
                error
            ))
        })?,
        None => BlobPins::default(),
    };
    let now = chrono::Utc::now().timestamp();
    let mut report = GcReport::default();

    // Mark: blobs with at least one source reference whose file still exists
    // are referenced; explicit pins add on top.
    let mut referenced: std::collections::HashSet<String> = pins.pinned.iter().cloned().collect();
    {
        let tx = db
            .begin_read()
            .map_err(|error| MsvcKitError::Database(error.to_string()))?;
        let table = tx
            .open_table(SOURCE_TABLE)
            .map_err(|error| MsvcKitError::Database(error.to_string()))?;
        for row in table
            .iter()
            .map_err(|error| MsvcKitError::Database(error.to_string()))?
        {
            let (key, value) = row.map_err(|error| MsvcKitError::Database(error.to_string()))?;
            let digest = key.value().to_string();
            let refs: Vec<BlobSourceRef> =
                bincode::serde::decode_from_slice(value.value(), bincode::config::standard())
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?
                    .0;
            if refs
                .iter()
                .any(|reference| Path::new(&reference.path).is_file())
            {
                referenced.insert(digest);
            }
        }
    }

    let hook_ref = hook
        .as_deref()
        .map(|action| action as &dyn Fn() -> Result<()>);
    for (digest, _) in list_blobs_secure(secure)? {
        if referenced.contains(&digest) {
            continue;
        }
        let blob = blob_relative(&digest);
        // Open the candidate once: size, digest, mtime and identity all come
        // from this handle, never from a re-resolved path.
        let mut opened = match secure.open_read(&blob) {
            Ok(Some(file)) => file,
            // Vanished between listing and opening: nothing to sweep.
            Ok(None) => continue,
            Err(error) => {
                report
                    .errors
                    .push(format!("Failed to inspect {digest}: {error}"));
                continue;
            }
        };
        let identity = opened.id;
        let size = opened.len()?;
        let modified = opened.modified()?;
        let observed_sha256 = opened.hash()?;
        drop(opened);
        let age_ok = modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|age| now - age.as_secs() as i64 >= pins.min_age_seconds as i64)
            .unwrap_or(false);
        if !age_ok {
            report.retained_young.push((digest, size));
            continue;
        }
        if dry_run {
            report.swept.push((digest, size));
            continue;
        }
        match secure.remove_verified_hooked(&blob, identity, &observed_sha256, hook_ref) {
            Ok(VerifiedRemoval::Removed) => {
                // Drop the index entry after the file is gone: a crash
                // between the two leaves an entry for a missing blob, which
                // reconciliation tolerates.
                let tx = db
                    .begin_write()
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                {
                    let mut table = tx
                        .open_table(SOURCE_TABLE)
                        .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                    table
                        .remove(digest.as_str())
                        .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                }
                tx.commit()
                    .map_err(|error| MsvcKitError::Database(error.to_string()))?;
                report.swept.push((digest, size));
            }
            // The name no longer resolved to the object we verified (or it is
            // not a regular file). Never delete it; keep the index entry and
            // surface the condition so a human can recover the cache.
            Ok(VerifiedRemoval::Missing) => report
                .needs_recovery
                .push(format!("{digest}: vanished before deletion")),
            Ok(VerifiedRemoval::Modified) => report
                .needs_recovery
                .push(format!("{digest}: bytes changed before deletion")),
            Ok(VerifiedRemoval::NotRegular) => report
                .needs_recovery
                .push(format!("{digest}: not a regular file")),
            Ok(VerifiedRemoval::Substituted) => report
                .needs_recovery
                .push(format!("{digest}: name was substituted")),
            Err(error) => report
                .errors
                .push(format!("Failed to remove {digest}: {error}")),
        }
    }
    Ok(report)
}

/// Root-relative path of a blob (`blobs/sha256/<xx>/<digest>`).
fn blob_relative(digest: &str) -> PathBuf {
    Path::new(BLOBS_DIR).join(&digest[..2]).join(digest)
}

/// Enumerate blobs through handle-relative, no-follow directory listings.
///
/// The `blobs` and `blobs/sha256` components are resolved by the secure layer,
/// which opens each component with no-follow semantics; a reparse point at
/// either level is rejected rather than followed. Shard entries that are not
/// real directories (symlinks/junctions/files) and leaf entries that are not
/// regular files are skipped, and a name whose shard does not match its first
/// two hex chars is not a blob this store owns.
fn list_blobs_secure(secure: &SecureRoot) -> Result<Vec<(String, u64)>> {
    let mut out = Vec::new();
    let blobs = Path::new(BLOBS_DIR);
    match secure.classify_kind(blobs) {
        Ok(None) => return Ok(out),
        Ok(Some(EntryKind::Dir)) => {}
        Ok(Some(_)) => return Ok(out),
        Err(error) => return Err(error),
    }
    for (shard_name, shard_kind) in secure.list_dir(blobs)? {
        if shard_kind != EntryKind::Dir {
            continue;
        }
        let shard_name = shard_name.to_string_lossy().to_ascii_lowercase();
        let shard = blobs.join(&shard_name);
        for (leaf_name, leaf_kind) in secure.list_dir(&shard)? {
            if leaf_kind != EntryKind::File {
                continue;
            }
            let name = leaf_name.to_string_lossy().to_ascii_lowercase();
            // 64 hex chars and the shard must be its first two chars.
            if name.len() != 64
                || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
                || name[..2] != shard_name
            {
                continue;
            }
            let relative = shard.join(&name);
            let Some(mut opened) = secure.open_read(&relative)? else {
                continue;
            };
            let size = opened.len()?;
            out.push((name, size));
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn store() -> (tempfile::TempDir, BlobStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).unwrap();
        (dir, store)
    }

    fn write_source(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn sha_of_file(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(path).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        hex::encode(hasher.finalize())
    }

    #[tokio::test]
    async fn same_content_imported_twice_yields_one_blob() {
        let (dir, store) = store();
        let a = write_source(dir.path(), "a.vsix", b"payload");
        let b = write_source(dir.path(), "b.vsix", b"payload");

        let first = store.import_file(&a).await.unwrap();
        let second = store.import_file(&b).await.unwrap();

        let ImportOutcome::Imported { digest, .. } = first else {
            panic!("first import must import");
        };
        assert!(matches!(second, ImportOutcome::AlreadyPresent { .. }));
        assert!(store.contains_blob(&digest));
        assert_eq!(store.list_blobs().unwrap().len(), 1, "one blob per content");

        let refs = store.sources(&digest).await.unwrap();
        assert_eq!(refs.len(), 2, "both source files recorded");
    }

    #[tokio::test]
    async fn verify_quarantines_corrupted_blobs() {
        let (dir, store) = store();
        let source = write_source(dir.path(), "payload.vsix", b"good bytes");
        let outcome = store.import_file(&source).await.unwrap();
        let ImportOutcome::Imported { digest, .. } = outcome else {
            panic!("expected import");
        };

        std::fs::write(store.blob_path(&digest), b"corrupted!!").unwrap();
        assert!(!store.verify_blob(&digest).await.unwrap());
        assert!(!store.contains_blob(&digest), "corrupt blob removed");
        assert!(
            store
                .root()
                .join(QUARANTINE_DIR)
                .read_dir()
                .unwrap()
                .count()
                >= 1,
            "quarantine holds the corrupted bytes"
        );
    }

    #[tokio::test]
    async fn gc_dry_run_changes_nothing_and_respects_pins() {
        let (dir, store) = store();
        let source = write_source(dir.path(), "payload.vsix", b"referenced");
        let other = write_source(dir.path(), "orphan.vsix", b"orphan");
        let referenced = store.import_file(&source).await.unwrap();
        store.import_file(&other).await.unwrap();
        let ImportOutcome::Imported {
            digest: ref_digest, ..
        } = referenced
        else {
            panic!();
        };
        let orphan_digest = sha_of_file(&other);

        // Simulate the orphan's source file being cleaned up: without a live
        // source the blob becomes a GC candidate.
        std::fs::remove_file(&other).unwrap();

        store.pin(&ref_digest).unwrap();

        let report = store.gc(true).await.unwrap();
        let swept: std::collections::HashSet<&str> = report
            .swept
            .iter()
            .map(|(digest, _)| digest.as_str())
            .collect();
        assert!(swept.contains(orphan_digest.as_str()));
        assert!(
            !swept.contains(ref_digest.as_str()),
            "pinned blob never swept"
        );

        // Dry run changed nothing.
        assert!(store.contains_blob(ref_digest.as_str()));
        assert!(store.contains_blob(orphan_digest.as_str()));

        // Real sweep removes the orphan but keeps the pinned blob.
        let report = store.gc(false).await.unwrap();
        assert!(report
            .swept
            .iter()
            .any(|(digest, _)| digest.as_str() == orphan_digest));
        assert!(store.contains_blob(ref_digest.as_str()));
        assert!(!store.contains_blob(orphan_digest.as_str()));

        // Re-running is idempotent.
        let report = store.gc(false).await.unwrap();
        assert!(report.swept.is_empty());
    }

    #[tokio::test]
    async fn gc_never_sweeps_younger_than_retention() {
        let (dir, store) = store();
        let source = write_source(dir.path(), "fresh.vsix", b"fresh");
        store.import_file(&source).await.unwrap();
        store
            .save_pins(&BlobPins {
                pinned: Default::default(),
                min_age_seconds: 3600,
            })
            .unwrap();
        // The source file is gone, so the blob is unreferenced but young.
        std::fs::remove_file(&source).unwrap();
        let report = store.gc(false).await.unwrap();
        assert!(report.swept.is_empty(), "{report:?}");
        assert_eq!(report.retained_young.len(), 1);
        assert_eq!(store.list_blobs().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn migration_is_re_runnable_without_data_loss() {
        let (dir, store) = store();
        let source = write_source(dir.path(), "payload.vsix", b"same bytes");
        let first = store.import_file(&source).await.unwrap();
        let second = store.import_file(&source).await.unwrap();
        assert!(matches!(first, ImportOutcome::Imported { .. }));
        assert!(matches!(second, ImportOutcome::AlreadyPresent { .. }));
        let ImportOutcome::Imported { digest, .. } = first else {
            panic!()
        };
        assert!(store.verify_blob(&digest).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_digests_are_rejected() {
        let _store = store();
        assert!(BlobStore::validate_digest("nope").is_err());
        assert!(BlobStore::validate_digest("sha256:zz").is_err());
        let valid = "a".repeat(64);
        assert_eq!(
            BlobStore::validate_digest(&format!("sha256:{valid}")).unwrap(),
            valid
        );
    }

    #[tokio::test]
    async fn gc_refuses_invalid_pins_without_mutation() {
        let (dir, store) = store();
        let source = write_source(dir.path(), "payload.vsix", b"bytes");
        let ImportOutcome::Imported { digest, .. } = store.import_file(&source).await.unwrap()
        else {
            panic!()
        };
        std::fs::remove_file(&source).unwrap();
        // Corrupt the pins document; GC must refuse rather than treat it as
        // "no pins" and sweep the (possibly pinned) blob.
        std::fs::write(store.root().join(PINS_FILE), b"{not json").unwrap();
        let before = store.list_blobs().unwrap();
        let err = store.gc(false).await.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("pins"), "{err}");
        let err_dry = store.gc(true).await.unwrap_err();
        assert!(
            err_dry.to_string().to_lowercase().contains("pins"),
            "{err_dry}"
        );
        assert_eq!(before, store.list_blobs().unwrap(), "store unchanged");
        assert!(store.contains_blob(&digest));
    }

    #[tokio::test]
    async fn gc_ignores_non_owned_shard_entries() {
        let (_dir, store) = store();
        // Plant a file directly under blobs/sha256/ whose name does not match
        // a 64-hex digest, plus a wrong-shard name; neither is a blob this
        // store owns, so GC must not touch them.
        let blobs = store.root().join(BLOBS_DIR);
        std::fs::create_dir_all(blobs.join("zz")).unwrap();
        let foreign = blobs.join("zz").join("not-a-digest.txt");
        std::fs::write(&foreign, b"keep me").unwrap();
        let wrong_shard = blobs.join("zz").join("aa".repeat(32));
        std::fs::write(&wrong_shard, b"wrong shard").unwrap();
        store.gc(false).await.unwrap();
        assert_eq!(std::fs::read(&foreign).unwrap(), b"keep me");
        assert_eq!(std::fs::read(&wrong_shard).unwrap(), b"wrong shard");
    }

    #[tokio::test]
    async fn concurrent_import_publishes_verified_blob() {
        let (dir, store) = store();
        let a = write_source(dir.path(), "a.vsix", b"same content");
        let b = write_source(dir.path(), "b.vsix", b"same content");
        let store_a = store.clone();
        let store_b = store.clone();
        let (ra, rb) = tokio::join!(async move { store_a.import_file(&a).await }, async move {
            store_b.import_file(&b).await
        },);
        ra.unwrap();
        rb.unwrap();
        let blobs = store.list_blobs().unwrap();
        assert_eq!(blobs.len(), 1, "exactly one published blob");
        let (digest, _) = &blobs[0];
        assert!(store.verify_blob(digest).await.unwrap(), "blob verifies");
        // No shared partial left behind.
        let partials = store
            .root()
            .join(PARTIAL_DIR)
            .read_dir()
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(partials, 0, "no leftover partial files");
    }

    // -------------------------------------------------------------------------
    // GC must never follow a reparse point out of the cache root.
    // -------------------------------------------------------------------------

    /// Create a directory reparse point. Windows uses a junction (`mklink /J`,
    /// no elevation required); Unix uses a symlink. Returns false when the
    /// platform refuses link creation, so the caller can skip gracefully.
    fn make_dir_link(link: &Path, target: &Path) -> bool {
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

    /// Create a file reparse point (plain symlink; also valid on Windows in
    /// most environments where junctions work for the shard-level tests).
    fn make_file_link(link: &Path, target: &Path) -> bool {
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

    /// An outside tree shaped exactly like a blob store, so a link planted at
    /// any store level resolves to a valid `sha256/<xx>/<digest>` victim that
    /// the sweep must never delete. Returns `(outside_root, digest, victim)`.
    fn planted_outside_blob(guard: &tempfile::TempDir) -> (PathBuf, String, PathBuf) {
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let bytes = b"do not delete me - outside the cache root";
        std::fs::write(outside.join("victim.txt"), bytes).unwrap();
        let digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            hex::encode(hasher.finalize())
        };
        let shard = &digest[..2];
        std::fs::create_dir_all(outside.join("sha256").join(shard)).unwrap();
        let victim = outside.join("sha256").join(shard).join(&digest);
        std::fs::write(&victim, bytes).unwrap();
        (outside, digest, victim)
    }

    /// Import one blob and age it out of the retention window so the sweep
    /// considers it a candidate.
    async fn aged_unreferenced_blob(store: &BlobStore, guard: &tempfile::TempDir) -> String {
        let source = write_source(guard.path(), "aged.vsix", b"aged blob");
        let ImportOutcome::Imported { digest, .. } = store.import_file(&source).await.unwrap()
        else {
            panic!("expected import");
        };
        std::fs::remove_file(&source).unwrap();
        store.save_pins(&BlobPins::default()).unwrap();
        digest
    }

    /// A reparse point planted at `blobs` itself must not redirect the
    /// enumeration: the outside victim stays untouched and nothing is swept.
    /// GC may either refuse the store (fail closed) or report an empty sweep;
    /// it must never follow the link.
    #[tokio::test]
    async fn gc_does_not_follow_reparse_point_at_blobs_component() {
        let (guard, store) = store();
        let aged = aged_unreferenced_blob(&store, &guard).await;
        let (outside, victim_digest, victim) = planted_outside_blob(&guard);
        // Real blob directory moves aside; `blobs` becomes a link to outside.
        let real_blobs = guard.path().join("blobs-real");
        std::fs::rename(store.root().join("blobs"), &real_blobs).unwrap();
        if !make_dir_link(&store.root().join("blobs"), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point here");
            return;
        }

        let outcome = store.gc(false).await;
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not delete me - outside the cache root",
            "the outside victim must never be deleted"
        );
        match outcome {
            // Fail closed: the store refuses to enumerate through the link.
            Err(_) => {}
            Ok(report) => {
                assert!(
                    !report
                        .swept
                        .iter()
                        .any(|(digest, _)| digest == &victim_digest),
                    "the outside victim must not be swept: {report:?}"
                );
                assert!(
                    !report.swept.iter().any(|(digest, _)| digest == &aged),
                    "the real blob is behind the link; the sweep must not follow it: {report:?}"
                );
            }
        }
        assert!(real_blobs.join("sha256").exists(), "real tree untouched");
    }

    /// A reparse point planted at `blobs/sha256` must not redirect the sweep.
    #[tokio::test]
    async fn gc_does_not_follow_reparse_point_at_sha256_component() {
        let (guard, store) = store();
        let _aged = aged_unreferenced_blob(&store, &guard).await;
        let (outside, victim_digest, victim) = planted_outside_blob(&guard);
        // `sha256` becomes a link to the outside directory.
        let real_sha = guard.path().join("sha256-real");
        std::fs::rename(store.root().join(BLOBS_DIR), &real_sha).unwrap();
        if !make_dir_link(&store.root().join(BLOBS_DIR), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point here");
            return;
        }

        let report = store.gc(false).await.unwrap();
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not delete me - outside the cache root",
            "the outside victim must never be deleted"
        );
        assert!(
            !report
                .swept
                .iter()
                .any(|(digest, _)| digest == &victim_digest),
            "the outside victim must not be swept: {report:?}"
        );
    }

    /// A reparse point planted at a shard directory must not redirect the
    /// sweep into its target. The shard is planted under the victim digest's
    /// own shard name, which the exploit needs in order to pass the name check.
    #[tokio::test]
    async fn gc_does_not_follow_reparse_point_at_shard() {
        let (guard, store) = store();
        let _aged = aged_unreferenced_blob(&store, &guard).await;
        let (outside, victim_digest, victim) = planted_outside_blob(&guard);
        let blobs = store.root().join(BLOBS_DIR);
        let planted = &victim_digest[..2];
        // Link `blobs/sha256/<xx>` at the outside root, which contains a
        // `sha256/<xx>/<digest>` victim. There is no real shard of that name
        // in the store, so nothing needs to be moved aside.
        if blobs.join(planted).exists() {
            let moved = guard.path().join(format!("{planted}-real"));
            std::fs::rename(blobs.join(planted), &moved).unwrap();
        }
        if !make_dir_link(&blobs.join(planted), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point here");
            return;
        }

        let outcome = store.gc(false).await;
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not delete me - outside the cache root",
            "the outside victim must never be deleted"
        );
        match outcome {
            Err(_) => {}
            Ok(report) => assert!(
                !report
                    .swept
                    .iter()
                    .any(|(digest, _)| digest == &victim_digest),
                "the outside victim must not be swept: {report:?}"
            ),
        }
    }

    /// A reparse point planted at a blob leaf must never be followed or
    /// deleted as that digest.
    #[tokio::test]
    async fn gc_does_not_follow_reparse_point_at_blob_leaf() {
        let (guard, store) = store();
        let aged = aged_unreferenced_blob(&store, &guard).await;
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_target = outside.join("leaf-target.txt");
        std::fs::write(&outside_target, b"outside bytes").unwrap();

        let blob = store.root().join(BLOBS_DIR).join(&aged[..2]).join(&aged);
        std::fs::remove_file(&blob).unwrap();
        if !make_file_link(&blob, &outside_target) {
            eprintln!("SKIP: cannot create a file reparse point here");
            return;
        }

        let report = store.gc(false).await.unwrap();
        assert_eq!(
            std::fs::read(&outside_target).unwrap(),
            b"outside bytes",
            "the outside target of the leaf link must never be deleted"
        );
        assert!(
            !report.swept.iter().any(|(digest, _)| digest == &aged),
            "a reparse-point leaf is not a blob this store owns: {report:?}"
        );
    }

    /// Static-link safety at `BlobStore::open`: a reparse point at the
    /// `blobs` component fails closed instead of being adopted.
    #[tokio::test]
    async fn open_refuses_reparse_point_at_blobs_component() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("cache-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let real_blobs = guard.path().join("blobs-real");
        std::fs::create_dir_all(&real_blobs).unwrap();
        if !make_dir_link(&root.join("blobs"), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point here");
            return;
        }
        let error = BlobStore::open(&root).unwrap_err();
        assert!(
            !outside.join(BLOBS_DIR).exists()
                && !outside.join("sha256").exists()
                && !outside.join("partial").exists()
                && !outside.join("quarantine").exists(),
            "opening must not create store directories through the link"
        );
        let _ = error;
    }

    /// TOCTOU: the shard directory is swapped for a junction after the sweep
    /// pinned its parent handle. The deletion must land in the real (renamed)
    /// shard, never in the junction target.
    #[tokio::test]
    async fn gc_delete_is_anchored_when_shard_is_swapped_after_pin() {
        let (guard, store) = store();
        let aged = aged_unreferenced_blob(&store, &guard).await;
        let (outside, victim_digest, victim) = planted_outside_blob(&guard);
        let blobs_for_hook = store.root().join(BLOBS_DIR);
        let blobs_for_assert = blobs_for_hook.clone();
        let planted = aged[..2].to_string();
        let planted_for_hook = planted.clone();
        let outside_for_hook = outside.clone();

        let report = store
            .gc_hooked(
                false,
                &GcFaultHook::before_delete(move || {
                    let moved = blobs_for_hook.join(format!("{planted_for_hook}-real"));
                    if std::fs::rename(blobs_for_hook.join(&planted_for_hook), &moved).is_err() {
                        return Ok(());
                    }
                    let _ =
                        make_dir_link(&blobs_for_hook.join(&planted_for_hook), &outside_for_hook);
                    Ok(())
                }),
            )
            .await
            .unwrap();

        if !blobs_for_assert.join(&planted).is_symlink() {
            eprintln!("SKIP: cannot swap the shard for a reparse point here");
            return;
        }
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not delete me - outside the cache root",
            "the junction target must never be deleted"
        );
        assert!(
            !report
                .swept
                .iter()
                .any(|(digest, _)| digest == &victim_digest),
            "the outside victim must not be swept: {report:?}"
        );
        // The real blob was deleted through the pinned handle.
        assert!(
            !blobs_for_assert
                .join(format!("{planted}-real"))
                .join(&aged)
                .exists(),
            "the real blob was swept through the pinned handle"
        );
        assert!(
            report.swept.iter().any(|(digest, _)| digest == &aged),
            "{report:?}"
        );
    }

    /// TOCTOU: the blob leaf is replaced by a symlink after the sweep opened
    /// and verified it. The identity check must refuse to delete the
    /// substitution and must not touch its outside target.
    #[tokio::test]
    async fn gc_refuses_blob_replaced_by_symlink_after_open() {
        let (guard, store) = store();
        let aged = aged_unreferenced_blob(&store, &guard).await;
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_target = outside.join("leaf-target.txt");
        std::fs::write(&outside_target, b"outside bytes").unwrap();
        let aged_for_hook = aged.clone();
        let outside_for_hook = outside_target.clone();

        let report = store
            .gc_hooked(
                false,
                &GcFaultHook::before_delete(move || {
                    let blob = outside_for_hook
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join(BLOBS_DIR)
                        .join(&aged_for_hook[..2])
                        .join(&aged_for_hook);
                    let _ = std::fs::remove_file(&blob);
                    #[cfg(windows)]
                    {
                        let _ = std::os::windows::fs::symlink_file(&outside_for_hook, &blob);
                    }
                    #[cfg(unix)]
                    {
                        let _ = std::os::unix::fs::symlink(&outside_for_hook, &blob);
                    }
                    Ok(())
                }),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(&outside_target).unwrap(),
            b"outside bytes",
            "the symlink target must never be deleted"
        );
        assert!(
            !report.swept.iter().any(|(digest, _)| digest == &aged),
            "the substituted leaf must not be reported as swept: {report:?}"
        );
        assert!(
            report
                .needs_recovery
                .iter()
                .any(|entry| entry.contains(&aged)),
            "the substitution must be surfaced for recovery: {report:?}"
        );
    }

    /// TOCTOU: the blob leaf is replaced by a different file with identical
    /// bytes. The identity check must detect the substitution and keep the
    /// cache index entry instead of recording a sweep.
    ///
    /// The replacement is created *before* the hook and moved into place with
    /// a rename, so its object identity is distinct by construction. (Remove
    /// followed by copy can let the filesystem reuse the freed inode, which
    /// would make this test nondeterministic.)
    #[tokio::test]
    async fn gc_detects_identity_substitution_with_identical_bytes() {
        let (guard, store) = store();
        let aged = aged_unreferenced_blob(&store, &guard).await;
        let replacement = guard.path().join("replacement-blob");
        std::fs::write(&replacement, b"aged blob").unwrap();
        let blob_for_hook = store.root().join(BLOBS_DIR).join(&aged[..2]).join(&aged);
        let replacement_for_hook = replacement.clone();
        let blob_for_swap = blob_for_hook.clone();

        let report = store
            .gc_hooked(
                false,
                &GcFaultHook::before_delete(move || {
                    std::fs::remove_file(&blob_for_swap).unwrap();
                    std::fs::rename(&replacement_for_hook, &blob_for_swap).unwrap();
                    Ok(())
                }),
            )
            .await
            .unwrap();

        assert!(
            !report.swept.iter().any(|(digest, _)| digest == &aged),
            "a substituted object must not be reported as swept: {report:?}"
        );
        assert!(
            report
                .needs_recovery
                .iter()
                .any(|entry| entry.contains(&aged)),
            "the substitution must be surfaced for recovery: {report:?}"
        );
        assert!(
            blob_for_hook.exists(),
            "the replacement file must survive the refused deletion"
        );
    }
}
