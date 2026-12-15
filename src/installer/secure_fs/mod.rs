//! Handle-anchored filesystem operations for the installation root.
//!
//! Transaction validation used to be path-based: a path was checked with
//! `symlink_metadata` and then mutated with a second path-based call
//! (`std::fs::copy`, `std::fs::rename`, ...). An attacker who can modify
//! directory entries concurrently could replace an already-validated
//! directory with a symlink, junction, or another reparse point between the
//! check and the mutation, and the mutation would follow it outside the
//! install root.
//!
//! This module removes that window by binding every mutation to an **open
//! directory handle**:
//!
//! 1. [`SecureRoot::open`] opens the install root once and refuses a root that
//!    is itself a reparse point.
//! 2. Every operation resolves a *root-relative* path by opening one path
//!    component at a time, each time relative to the directory handle opened
//!    for its parent (`openat` on Unix, `NtCreateFile` with `RootDirectory` on
//!    Windows), with no-follow semantics. A component that is a symlink,
//!    junction, or mount point is refused when it is opened.
//! 3. The leaf mutation (create, rename, unlink, ...) is performed relative to
//!    the **already-opened parent directory handle**, never by re-resolving the
//!    path. A directory entry swapped after the parent handle was opened cannot
//!    redirect the mutation: the handle pins the directory object, not the
//!    name.
//!
//! # Security contract
//!
//! In scope (guaranteed by this module):
//!
//! - No transaction write may escape the install root through a symlink,
//!   junction, or other reparse point, including os-level replacements that
//!   happen concurrently with the operation.
//! - Intermediate directory components are protected, not only the final
//!   component.
//! - No backup operation moves a file from outside the install root.
//! - No rollback or recovery operation mutates files outside the install root.
//! - Validation and mutation are tied to the same directory/file handles.
//! - Unsupported platforms fail closed: there is no fallback to path-based
//!   [`std::fs`] mutations.
//!
//! Explicitly out of scope:
//!
//! - An attacker who can modify file **contents** inside the root (they can
//!   already write there; content drift is detected by hashes and reported,
//!   not prevented).
//! - Privileged attackers (Administrator/root, `CAP_SYS_ADMIN`, mount
//!   privileges, kernel/filesystem compromise).
//! - The ancestors of the configured install root itself: the root path is the
//!   trust anchor chosen by the caller.
//! - External processes the installer delegates to (the Windows Installer
//!   `msiexec` administrative extraction writes by path and cannot be
//!   handle-anchored; see `docs/SECURE-FILESYSTEM-AUDIT.md`).
//!
//! # Platform implementations
//!
//! - Unix: `openat`/`mkdirat`/`renameat`/`unlinkat`/`statat` relative to
//!   directory file descriptors, `O_NOFOLLOW` on every component. Implemented
//!   with the `rustix` crate, which is already part of the dependency graph.
//! - Windows: `NtCreateFile` with `OBJECT_ATTRIBUTES::RootDirectory` (the only
//!   handle-relative create/open primitive on Windows), `FILE_OPEN_REPARSE_POINT`
//!   on every component, reparse tags checked through the opened handle with
//!   `GetFileInformationByHandleEx(FileAttributeTagInfo)`, and
//!   `NtSetInformationFile(FileRenameInformation)` for handle-relative renames.
//!
//! The module is crate-private on purpose: it is a security boundary for the
//! transaction code, not a public API.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

// `transaction` is used only by the Unix quarantine recovery path (and its
// tests); Windows deletion is not capture-based, so the import is Unix-only to
// keep the Windows build warning-free.
#[cfg(not(windows))]
use super::transaction;
use crate::error::{MsvcKitError, Result};

/// Identity of one filesystem object (device + inode on Unix, volume serial +
/// file id on Windows). Used to prove that a path still resolves to the object
/// a transaction mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObjectId {
    /// Device / volume serial number.
    pub volume: u64,
    /// Inode or NTFS file id (two 64-bit halves; the high half is zero on Unix).
    pub id: [u64; 2],
}

/// What a path currently is, without following reparse points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Dir,
    /// A symlink, junction, mount point, or any other reparse point.
    Reparse,
}

/// The quarantine capture marker (`msvc-kit.clean-quarantine.v1`), written
/// **before** an entry is renamed into the quarantine so a crash at any later
/// point still leaves a record that lets recovery restore the original.
#[cfg(not(windows))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QuarantineMarker {
    schema: String,
    /// Root-relative path the entry was captured from (canonical).
    original: String,
    /// Digest the caller verified before capture (for identity checks).
    expected_sha256: String,
    recorded_at: chrono::DateTime<chrono::Utc>,
}

#[cfg(not(windows))]
const QUARANTINE_MARKER_SCHEMA: &str = "msvc-kit.clean-quarantine.v1";
#[cfg(not(windows))]
const QUARANTINE_ITEM_NAME: &str = "item";
#[cfg(not(windows))]
const QUARANTINE_MARKER_NAME: &str = "CAPTURE.json";

/// Outcome of an identity-checked deletion (see
/// [`SecureRoot::remove_verified_hooked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifiedRemoval {
    /// The exact object that was opened and hashed was deleted.
    Removed,
    /// Nothing exists at the path.
    Missing,
    /// The entry is not a regular file (directory, symlink, junction, FIFO,
    /// device, ...). Nothing was deleted.
    NotRegular,
    /// The entry is a regular file whose bytes no longer match the expected
    /// digest. It was left in place (restored when the platform captured it).
    Modified,
    /// The name no longer resolves to the object that was opened and hashed.
    /// The replacement was not deleted.
    Substituted,
}

/// A file opened through the secure layer.
pub(crate) struct SecureFile {
    file: std::fs::File,
    /// Identity of the opened object, captured at open time.
    pub(crate) id: ObjectId,
}

impl std::fmt::Debug for SecureFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureFile").field("id", &self.id).finish()
    }
}

impl SecureFile {
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        self.file.write_all(bytes)?;
        Ok(())
    }

    pub(crate) fn sync_all(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Read from the current position into `buffer`. Only needed by the
    /// Windows/test MSI import path.
    #[cfg(any(windows, test))]
    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        use std::io::Read as _;
        Ok(self.file.read(buffer)?)
    }

    /// Read the whole file from the start.
    pub(crate) fn read_all(&mut self) -> Result<Vec<u8>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        self.file.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        self.file.read_to_end(&mut out)?;
        Ok(out)
    }

    /// SHA-256 of the file contents, read from this handle.
    pub(crate) fn hash(&mut self) -> Result<String> {
        use sha2::{Digest as _, Sha256};
        use std::io::{Read as _, Seek as _, SeekFrom};
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = self.file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    pub(crate) fn len(&mut self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// Modification time read from this handle (not re-resolved by path).
    pub(crate) fn modified(&self) -> Result<std::time::SystemTime> {
        Ok(self.file.metadata()?.modified()?)
    }
}

/// A handle-anchored view of the installation root.
pub(crate) struct SecureRoot {
    dir: imp::DirHandle,
    path: PathBuf,
}

impl std::fmt::Debug for SecureRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureRoot")
            .field("path", &self.path)
            .finish()
    }
}

impl SecureRoot {
    /// Open `root` as the trust anchor. Refuses a root that is a reparse point.
    pub(crate) fn open(root: &Path) -> Result<Self> {
        let path = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        // Early, path-based diagnostic on the trust anchor itself; the
        // authoritative check is the handle opened below, which refuses a
        // root that is (or became) a reparse point.
        super::path_safety::check_no_reparse_within(&path, &path)?;
        let dir = imp::open_root(&path)?;
        Ok(Self { dir, path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open an existing subdirectory as its own anchor.
    pub(crate) fn subdir(&self, relative: &Path) -> Result<Self> {
        let parent = self
            .walk_parent(relative, false)?
            .ok_or_else(|| missing(relative))?;
        let child = imp::open_dir_required(parent.handle(self), &parent.leaf, relative)?;
        Ok(Self {
            dir: child,
            path: self.path.join(relative),
        })
    }

    /// Create every missing component of `relative` as a real directory.
    pub(crate) fn ensure_dir(&self, relative: &Path) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_or_open_dir(parent.handle(self), &parent.leaf, relative)?;
        Ok(())
    }

    /// Create one new directory; fails if the entry already exists.
    pub(crate) fn create_dir(&self, relative: &Path) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_dir(parent.handle(self), &parent.leaf, relative)
    }

    /// Create one new directory with restrictive owner-only permissions
    /// (`0o700`); fails if the entry already exists. Used for quarantine run
    /// directories that must not be traversable by other users. Unix-only:
    /// Windows deletion is not capture-based and has no quarantine.
    #[cfg(not(windows))]
    pub(crate) fn create_dir_private(&self, relative: &Path) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_dir_private(parent.handle(self), &parent.leaf, relative)
    }

    /// Classify a path without following reparse points. A reparse point is an
    /// error (callers never accept one as a file or directory).
    pub(crate) fn classify(&self, relative: &Path) -> Result<Option<EntryKind>> {
        match self.classify_kind(relative)? {
            Some(EntryKind::Reparse) => Err(reparse(relative)),
            other => Ok(other),
        }
    }

    /// Like [`Self::classify`], but reports a reparse point as
    /// [`EntryKind::Reparse`] instead of an error. Used where a symlink or
    /// junction is a *reported outcome* (for example uninstall keeps entries
    /// it does not own) rather than a failure of the operation.
    pub(crate) fn classify_kind(&self, relative: &Path) -> Result<Option<EntryKind>> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(None);
        };
        imp::classify(parent.handle(self), &parent.leaf, relative)
    }

    /// List a directory's entries (names and kinds, never following links).
    pub(crate) fn list_dir(&self, relative: &Path) -> Result<Vec<(OsString, EntryKind)>> {
        if relative.as_os_str().is_empty() {
            return imp::list_children(&self.dir, relative);
        }
        let dir = self.subdir(relative)?;
        imp::list_children(&dir.dir, relative)
    }

    /// Open an existing regular file for reading.
    pub(crate) fn open_read(&self, relative: &Path) -> Result<Option<SecureFile>> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(None);
        };
        imp::open_file_read(parent.handle(self), &parent.leaf, relative)
    }

    /// Read a whole file, or `None` when it does not exist.
    pub(crate) fn read_file(&self, relative: &Path) -> Result<Option<Vec<u8>>> {
        match self.open_read(relative)? {
            Some(mut file) => Ok(Some(file.read_all()?)),
            None => Ok(None),
        }
    }

    /// SHA-256 of a file, or `None` when it does not exist. A reparse point or
    /// a non-regular file is an error.
    pub(crate) fn hash_file(&self, relative: &Path) -> Result<Option<String>> {
        match self.open_read(relative)? {
            Some(mut file) => Ok(Some(file.hash()?)),
            None => Ok(None),
        }
    }

    /// Create or truncate a regular file and return its handle. A reparse
    /// point at the final component is refused, never followed or truncated
    /// through. Extraction needs this replace semantics because several
    /// packages can contribute the same archive path (for example
    /// `_rels/.rels`) to one staging root.
    pub(crate) fn create_file_replacing(&self, relative: &Path) -> Result<SecureFile> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_file_replace(parent.handle(self), &parent.leaf, relative)
    }

    /// Copy `from` (root-relative, must be a regular file) to a newly created
    /// `to`. Returns the hash read back through the destination handle and the
    /// destination object identity.
    ///
    /// `hook` runs after the destination parent directory handle is pinned and
    /// before the destination file is created. It only exists so tests can
    /// deterministically substitute a directory entry *after* validation; the
    /// mutation itself is unaffected by the substitution because it uses the
    /// pinned handle.
    pub(crate) fn copy_file_hooked(
        &self,
        from: &Path,
        to: &Path,
        hook: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<(String, ObjectId)> {
        let mut source = self.open_read(from)?.ok_or_else(|| missing(from))?;
        let source_mode = imp::file_mode(&source);
        let destination = self.walk_parent(to, true)?.ok_or_else(|| missing(to))?;
        if let Some(hook) = hook {
            hook()?;
        }
        let mut target = imp::create_file(destination.handle(self), &destination.leaf, to)?;
        imp::copy_contents(&mut source, &mut target)?;
        imp::copy_mode(source_mode, &target)?;
        target.sync_all()?;
        let hash = target.hash()?;
        Ok((hash, target.id))
    }

    /// Rename `from` to `to`, both root-relative, refusing a source that is not
    /// a regular file and (when `expected` is given) refusing a source whose
    /// bytes changed.
    ///
    /// The source parent and destination parent directory handles are pinned
    /// before `hook` runs; the rename is performed relative to those handles.
    pub(crate) fn rename_verified_hooked(
        &self,
        from: &Path,
        to: &Path,
        expected: Option<&str>,
        hook: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<ObjectId> {
        let source = self
            .walk_parent(from, false)?
            .ok_or_else(|| missing(from))?;
        let source_id = {
            let mut opened = imp::open_file_read(source.handle(self), &source.leaf, from)?
                .ok_or_else(|| missing(from))?;
            if let Some(expected) = expected {
                let actual = opened.hash()?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(MsvcKitError::Other(format!(
                        "Refusing to move {:?}: its bytes changed (expected {expected}, found {actual})",
                        from
                    )));
                }
            }
            opened.id
        };
        let destination = self.walk_parent(to, true)?.ok_or_else(|| missing(to))?;
        if let Some(hook) = hook {
            hook()?;
        }
        imp::rename_child(
            source.handle(self),
            &source.leaf,
            destination.handle(self),
            &destination.leaf,
            false,
            from,
        )?;
        // Prove the entry that was moved is the object this operation opened;
        // a name swapped under us fails closed instead of being recorded as a
        // successful backup.
        let moved = imp::child_object_id(destination.handle(self), &destination.leaf, to)?;
        if moved != Some(source_id) {
            return Err(MsvcKitError::Other(format!(
                "Refusing to continue: {:?} was substituted while the transaction was moving it",
                to
            )));
        }
        Ok(source_id)
    }

    pub(crate) fn rename_verified(&self, from: &Path, to: &Path) -> Result<ObjectId> {
        self.rename_verified_hooked(from, to, None, None)
    }

    /// Delete one entry (file or reparse point). Missing is not an error.
    pub(crate) fn remove_file(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_entry(parent.handle(self), &parent.leaf, relative)
    }

    /// Delete `relative` only if the object at that name is still the one that
    /// was opened and hashed by the caller: `expected` is the identity
    /// observed through that handle and `expected_sha256` its digest.
    ///
    /// The entry is never deleted merely because a preceding `stat`/`hash`
    /// observed the right bytes:
    ///
    /// - Windows opens the object itself with `DELETE` access and verifies the
    ///   tag, directory flag, digest and file id **through that handle**, then
    ///   asks the kernel to delete that handle
    ///   (`FileDispositionInformation`). The delete therefore targets the
    ///   verified object even if its name was replaced.
    /// - Unix has no delete-by-descriptor primitive, so the entry is first
    ///   captured with one atomic rename into a fresh per-deletion directory
    ///   under `.msvc-kit/clean-quarantine/` (same filesystem, pinned parent).
    ///   The captured object is then hashed and identity-checked; only that
    ///   object is unlinked. A modified or substituted entry is renamed back
    ///   with a no-replace rename and reported instead of being deleted. This
    ///   needs the atomic no-replace rename primitive; platforms without it
    ///   fail closed before anything is moved.
    ///
    /// `hook` runs after the parent directory handle is pinned and before the
    /// platform deletion; tests use it to substitute entries deterministically
    /// at the security boundary.
    pub(crate) fn remove_verified_hooked(
        &self,
        relative: &Path,
        expected: ObjectId,
        expected_sha256: &str,
        hook: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<VerifiedRemoval> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(VerifiedRemoval::Missing);
        };
        if let Some(hook) = hook {
            hook()?;
        }
        #[cfg(windows)]
        {
            imp::remove_verified(
                parent.handle(self),
                &parent.leaf,
                relative,
                expected,
                expected_sha256,
            )
        }
        #[cfg(not(windows))]
        {
            self.remove_verified_captured(&parent, relative, expected, expected_sha256)
        }
    }

    /// Unix identity-checked deletion: atomically capture the name into a
    /// private directory, verify the captured object, then unlink only that
    /// object. Anything that fails verification is restored with a no-replace
    /// rename; a restore that cannot complete leaves the captured object in
    /// quarantine with a recovery marker (never silently lost).
    ///
    /// Every failure path after capture is handled explicitly through
    /// [`QuarantineGuard`]: the captured object is either restored to its
    /// original name, or left in an explicit recoverable state that
    /// [`SecureRoot::recover_quarantine`] resolves later.
    #[cfg(not(windows))]
    fn remove_verified_captured(
        &self,
        parent: &ParentAndLeaf,
        relative: &Path,
        expected: ObjectId,
        expected_sha256: &str,
    ) -> Result<VerifiedRemoval> {
        if !imp::supports_atomic_no_replace() {
            return Err(MsvcKitError::Other(format!(
                "Refusing to delete {:?}: this Unix target has no atomic no-replace rename, \
                 which identity-checked deletion needs to restore a captured entry",
                relative
            )));
        }
        let mut guard = match QuarantineGuard::capture(self, parent, relative, expected_sha256) {
            Ok(guard) => guard,
            Err(error) => {
                // The source was missing (capture never moved anything) or the
                // capture failed for another reason. Nothing was captured, so
                // this is a clean missing/error, not a stranded entry.
                return match error {
                    MsvcKitError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound => {
                        Ok(VerifiedRemoval::Missing)
                    }
                    other => Err(other),
                };
            }
        };
        match guard.classify_and_verify(expected) {
            Ok(outcome) => Ok(outcome),
            Err(verify_error) => {
                // The captured object must not be lost. Restore it; if that is
                // impossible, leave it recoverable and surface the location.
                guard.restore_or_recover(&verify_error)
            }
        }
    }

    /// Recover every captured quarantine entry that a previous Unix cleanup
    /// left stranded (a crash, an I/O error, or a restore whose original name
    /// was occupied).
    ///
    /// For each run directory under `.msvc-kit/clean-quarantine`:
    /// - a marker + `item` means the entry was captured but never resolved:
    ///   it is restored to its original name (no-replace); if the name is now
    ///   occupied, the entry is kept and a recovery error is surfaced;
    /// - a marker without an `item` means the capture never completed: the
    ///   marker is cleaned up;
    /// - an `item` without a marker is an old-format leftover with no known
    ///   original name: it is left in place and reported, never deleted.
    ///
    /// This must run before new deletions so a stranded entry is never
    /// overwritten by a later capture at the same path.
    #[cfg(not(windows))]
    pub(crate) fn recover_quarantine(&self) -> Result<()> {
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        let Some(kind) = self.classify_kind(&base)? else {
            return Ok(());
        };
        if kind != EntryKind::Dir {
            return Err(MsvcKitError::Other(format!(
                "Refusing to scan quarantine: {:?} is not a directory",
                base
            )));
        }
        for (name, kind) in self.list_dir(&base)? {
            if kind != EntryKind::Dir {
                continue;
            }
            let run_relative = base.join(&name);
            let marker_relative = run_relative.join(QUARANTINE_MARKER_NAME);
            let item_relative = run_relative.join(QUARANTINE_ITEM_NAME);
            let has_marker = self.classify(&marker_relative)?.is_some();
            let has_item = self.classify(&item_relative)?.is_some();
            // Validate every marker (schema + original path safety) before any
            // branch, including marker-only cleanup: a tampered marker must
            // never be silently accepted, even when there is no item to restore.
            let marker = if has_marker {
                Some(self.read_quarantine_marker(&run_relative)?)
            } else {
                None
            };
            if has_marker && has_item {
                let marker = marker.expect("checked above");
                let item = self
                    .walk_parent(&item_relative, false)?
                    .ok_or_else(|| missing(&item_relative))?;
                let restore = self.restore_quarantine_item(&marker, &item, &run_relative);
                if let Err(error) = restore {
                    // Keep the marker and item: the object is still recoverable.
                    return Err(MsvcKitError::Other(format!(
                        "Quarantine recovery for {:?} could not complete: {error}. The object \
                         remains under {:?} with its recovery marker",
                        marker.original, run_relative
                    )));
                }
            } else if has_marker && !has_item {
                // Capture never completed; nothing to restore. Clean the marker.
                let _ = self.remove_file(&marker_relative);
                let _ = self.remove_empty_dir(&run_relative);
                let _ = self.remove_empty_dir(&base);
            } else if has_item && !has_marker {
                // Old-format leftover: no known original name. Do not delete a
                // potentially valuable entry; leave it and surface it.
                return Err(MsvcKitError::Other(format!(
                    "Quarantine entry under {:?} has no capture marker and cannot be restored; \
                     it was left in place for manual resolution",
                    run_relative
                )));
            }
        }
        Ok(())
    }

    /// Restore a captured entry to its original path with a no-replace rename.
    /// On success the quarantine run directory is removed. When the original
    /// name is occupied, the captured entry is preserved and a recovery error
    /// is returned (the caller surfaces the exact location).
    #[cfg(not(windows))]
    fn restore_quarantine_item(
        &self,
        marker: &QuarantineMarker,
        item: &ParentAndLeaf,
        run_relative: &Path,
    ) -> Result<()> {
        // Resolve the original parent through a fresh no-follow walk; a
        // junction planted at the original path since capture is refused.
        let original = PathBuf::from(&marker.original);
        let Some(original_parent) = self.walk_parent(&original, false)? else {
            return Err(MsvcKitError::Other(format!(
                "Original path {:?} no longer has a resolvable parent",
                marker.original
            )));
        };
        // `item` is the captured object's parent (the quarantine run
        // directory) plus its leaf name; that is the rename source. The
        // destination is the original name in its (freshly walked) parent.
        match imp::rename_child(
            item.handle(self),
            &item.leaf,
            original_parent.handle(self),
            &original_parent.leaf,
            false,
            &original,
        ) {
            Ok(()) => {
                let _ = self.remove_file(&run_relative.join(QUARANTINE_MARKER_NAME));
                let _ = self.remove_empty_dir(run_relative);
                if let Some(base) = run_relative.parent() {
                    let _ = self.remove_empty_dir(base);
                }
                Ok(())
            }
            Err(error) => Err(MsvcKitError::Other(format!(
                "restore failed ({error}); the original name is occupied or the rename was refused"
            ))),
        }
    }

    /// Read a quarantine capture marker from a run directory.
    #[cfg(not(windows))]
    fn read_quarantine_marker(&self, run_relative: &Path) -> Result<QuarantineMarker> {
        let bytes = self
            .read_file(&run_relative.join(QUARANTINE_MARKER_NAME))?
            .ok_or_else(|| missing(&run_relative.join(QUARANTINE_MARKER_NAME)))?;
        let marker: QuarantineMarker = serde_json::from_slice(&bytes)?;
        if marker.schema != QUARANTINE_MARKER_SCHEMA {
            return Err(MsvcKitError::Other(format!(
                "Refusing to restore quarantine entry with unknown schema {:?}",
                marker.schema
            )));
        }
        // A marker is on-disk data: validate its original path before using it
        // as a restoration destination. Reject absolute paths, parent
        // traversal, and any non-normal root-relative component. The actual
        // restore also walks every component no-follow with a fresh handle.
        let original = PathBuf::from(&marker.original);
        if original.is_absolute()
            || original
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(MsvcKitError::Other(format!(
                "Refusing to restore quarantine entry with an unsafe original path {:?}",
                marker.original
            )));
        }
        Ok(marker)
    }

    /// Create one fresh per-deletion quarantine run directory under the pinned
    /// control tree, with restrictive owner-only permissions.
    ///
    /// The directory is created with `0o700` (owner-only) and its name is a
    /// fresh random value, so untrusted directory entries cannot be planted
    /// inside it and a stale run is detectable by its marker. The control base
    /// is created/opened through the secure root, so a reparse point on the
    /// path is refused rather than followed.
    #[cfg(not(windows))]
    fn create_quarantine_dir(&self) -> Result<PathBuf> {
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        self.ensure_dir(&base)?;
        let unique = format!(
            "run-{:016x}-{:08x}",
            rand::random::<u64>(),
            std::process::id()
        );
        let run_relative = base.join(unique);
        // Restrictive owner-only mode (0o700). The create goes through the
        // pinned parent handle; the mode is set on the opened directory.
        self.create_dir_private(&run_relative)?;
        Ok(run_relative)
    }

    /// Remove one directory that must already be empty.
    pub(crate) fn remove_empty_dir(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_dir(parent.handle(self), &parent.leaf, relative)
    }

    /// Recursively remove a directory tree. Every level is opened through a
    /// handle; reparse points inside the tree are unlinked, never followed.
    pub(crate) fn remove_dir_all(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_tree(parent.handle(self), &parent.leaf, relative)
    }

    /// Atomically replace `relative` with `bytes`: write a temporary file in
    /// the same pinned parent directory, flush it, then rename it over the
    /// target.
    pub(crate) fn write_file_atomic(&self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        let temp = temp_name(relative);
        let mut file = imp::create_file(parent.handle(self), &temp, relative)?;
        if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            let _ = imp::remove_entry(parent.handle(self), &temp, relative);
            return Err(error);
        }
        drop(file);
        if let Err(error) = imp::rename_child(
            parent.handle(self),
            &temp,
            parent.handle(self),
            &parent.leaf,
            true,
            relative,
        ) {
            let _ = imp::remove_entry(parent.handle(self), &temp, relative);
            return Err(error);
        }
        Ok(())
    }

    /// Append `bytes` to a file, creating it when missing. A reparse point at
    /// the file name is refused.
    pub(crate) fn append_file(&self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        let mut file = imp::open_file_append(parent.handle(self), &parent.leaf, relative)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }

    /// Open (creating if needed) the installation lock file.
    pub(crate) fn open_lock_file(&self, relative: &Path) -> Result<std::fs::File> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::open_lock_file(parent.handle(self), &parent.leaf, relative)
    }

    /// Collect every regular file below `relative` with its size and hash.
    /// Reparse points and non-regular entries are refused.
    pub(crate) fn collect_files(&self, relative: &Path) -> Result<Vec<(PathBuf, u64, String)>> {
        let dir = self.subdir(relative)?;
        let mut out = Vec::new();
        collect_recursive(&dir, Path::new(""), &mut out)?;
        Ok(out)
    }

    /// Verify that `relative` still resolves, through a fresh no-follow walk,
    /// to the object identified by `expected`.
    pub(crate) fn verify_visible(&self, relative: &Path, expected: ObjectId) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} does not exist after the write",
                relative
            )));
        };
        let actual = imp::child_object_id(parent.handle(self), &parent.leaf, relative)?;
        match actual {
            Some(actual) if actual == expected => Ok(()),
            Some(_) => Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} no longer resolves to the object this transaction wrote",
                relative
            ))),
            None => Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} vanished after the write",
                relative
            ))),
        }
    }

    /// Walk all components but the last, opening each as a real directory
    /// (creating missing ones when `create` is set). Returns `Ok(None)` when a
    /// component is missing and `create` is not set.
    fn walk_parent(&self, relative: &Path, create: bool) -> Result<Option<ParentAndLeaf>> {
        let components = normal_components(relative)?;
        let Some((leaf, directories)) = components.split_last() else {
            return Err(MsvcKitError::Other(format!(
                "Refusing empty relative path {:?}",
                relative
            )));
        };
        let mut current: Option<imp::DirHandle> = None;
        for name in directories {
            let parent = current.as_ref().unwrap_or(&self.dir);
            match imp::open_dir(parent, name, relative)? {
                Some(next) => current = Some(next),
                None if create => current = Some(imp::create_or_open_dir(parent, name, relative)?),
                None => return Ok(None),
            }
        }
        Ok(Some(ParentAndLeaf {
            parent: current,
            leaf: leaf.clone(),
        }))
    }
}

/// Parent directory handle for a walked path (`None` = the install root) plus
/// the leaf name to operate on.
struct ParentAndLeaf {
    parent: Option<imp::DirHandle>,
    leaf: OsString,
}

impl ParentAndLeaf {
    fn handle<'a>(&'a self, root: &'a SecureRoot) -> &'a imp::DirHandle {
        self.parent.as_ref().unwrap_or(&root.dir)
    }
}

fn collect_recursive(
    dir: &SecureRoot,
    prefix: &Path,
    out: &mut Vec<(PathBuf, u64, String)>,
) -> Result<()> {
    for (name, kind) in dir.list_dir(prefix)? {
        let relative = prefix.join(&name);
        match kind {
            EntryKind::Dir => collect_recursive(dir, &relative, out)?,
            EntryKind::File => {
                let mut file = dir
                    .open_read(&relative)?
                    .ok_or_else(|| missing(&relative))?;
                let size = file.len()?;
                let hash = file.hash()?;
                out.push((relative, size, hash));
            }
            EntryKind::Reparse => return Err(reparse(&relative)),
        }
    }
    Ok(())
}

fn normal_components(relative: &Path) -> Result<Vec<OsString>> {
    let mut out = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => out.push(name.to_os_string()),
            _ => {
                return Err(MsvcKitError::Other(format!(
                    "Refusing non-normal path component in {:?}",
                    relative
                )))
            }
        }
    }
    Ok(out)
}

/// The state of a Unix identity-checked deletion after the entry has been
/// captured into quarantine.
///
/// The captured entry must never be silently lost: once it is renamed into the
/// quarantine run directory, every subsequent outcome is handled explicitly —
/// the entry is either deleted (verified), restored to its original name, or
/// left in an explicit recoverable state (a capture marker plus the item, under
/// a known quarantine location) that [`SecureRoot::recover_quarantine`] later
/// resolves. This is a state machine, not an RAII destructor that could ignore
/// a restoration failure.
#[cfg(not(windows))]
struct QuarantineGuard<'a> {
    root: &'a SecureRoot,
    /// Original (capture source) parent and leaf.
    original_parent: &'a ParentAndLeaf,
    original: &'a Path,
    /// Digest the caller verified before capture (for the identity check).
    expected_sha256: String,
    /// Quarantine run directory (root-relative).
    run_relative: PathBuf,
    /// Quarantine parent (run directory) handle and the item leaf.
    quarantine: ParentAndLeaf,
    /// Whether the item is still captured in quarantine (not deleted).
    captured: bool,
}

#[cfg(not(windows))]
impl<'a> QuarantineGuard<'a> {
    /// Capture the current entry at `relative` into a fresh quarantine run
    /// directory, after writing a write-ahead marker so a crash at any later
    /// point leaves a recoverable record.
    ///
    /// Returns `Err` when the capture itself failed before anything was moved
    /// (the quarantine is cleaned up).
    fn capture(
        root: &'a SecureRoot,
        original_parent: &'a ParentAndLeaf,
        original: &'a Path,
        expected_sha256: &str,
    ) -> Result<Self> {
        let run_relative = root.create_quarantine_dir()?;
        let item_relative = run_relative.join(QUARANTINE_ITEM_NAME);
        let quarantine = root
            .walk_parent(&item_relative, true)?
            .ok_or_else(|| missing(&item_relative))?;
        // Write-ahead marker: the original path and the verified digest are
        // recorded BEFORE the rename, so a crash between marker and rename
        // (marker only) is cleaned by recovery, and a crash after the rename
        // (marker + item) is restored by recovery. The path spelling MUST be
        // preserved exactly: Unix filesystems are case-sensitive and recovery
        // needs the real path (a lowercased marker would restore `cl.exe` to
        // `cl.exe` under lowercased directories, or fail entirely). Ownership
        // keys are canonicalized separately — never reuse that key here.
        let marker = QuarantineMarker {
            schema: QUARANTINE_MARKER_SCHEMA.to_string(),
            original: original.to_string_lossy().replace('\\', "/"),
            expected_sha256: expected_sha256.to_string(),
            recorded_at: chrono::Utc::now(),
        };
        root.write_file_atomic(
            &run_relative.join(QUARANTINE_MARKER_NAME),
            &serde_json::to_vec_pretty(&marker)?,
        )?;
        // Atomic capture of *whatever* currently owns the name. From here on
        // the original name is free, so a failed verification can restore the
        // captured entry without ever overwriting something else.
        if let Err(error) = imp::rename_child(
            original_parent.handle(root),
            &original_parent.leaf,
            quarantine.handle(root),
            &quarantine.leaf,
            false,
            original,
        ) {
            // The capture failed before anything was moved: clean the marker
            // and the run directory.
            let _ = root.remove_file(&run_relative.join(QUARANTINE_MARKER_NAME));
            let _ = root.remove_empty_dir(&run_relative);
            if let Some(base) = run_relative.parent() {
                let _ = root.remove_empty_dir(base);
            }
            return Err(error);
        }
        Ok(Self {
            root,
            original_parent,
            original,
            expected_sha256: expected_sha256.to_string(),
            run_relative,
            quarantine,
            captured: true,
        })
    }

    /// Classify and verify the captured object. Returns the deletion outcome
    /// on success; an `Err` means the object is still captured and must be
    /// restored (the caller calls [`Self::restore_or_recover`]).
    fn classify_and_verify(&mut self, expected: ObjectId) -> Result<VerifiedRemoval> {
        let item_relative = self.run_relative.join(QUARANTINE_ITEM_NAME);
        // 1. Classify the captured object. A `?` here is an operational
        //    failure: the object is still captured, never lost.
        let captured_kind = imp::classify(
            self.quarantine.handle(self.root),
            &self.quarantine.leaf,
            &item_relative,
        )?;
        let Some(captured_kind) = captured_kind else {
            // The captured entry vanished from the quarantine: that is a
            // recoverable state (the item is gone; the marker remains).
            return Err(MsvcKitError::Other(format!(
                "Refusing to delete {:?}: the captured entry vanished from the quarantine \
                 before it could be verified",
                self.original
            )));
        };
        if captured_kind != EntryKind::File {
            // Not a regular file (a directory or reparse point was swapped in):
            // it is not ours to delete. Restore it.
            self.restore_captured_object()
        } else {
            // 2. Re-open and hash the captured object through its handle.
            let mut captured = imp::open_file_read(
                self.quarantine.handle(self.root),
                &self.quarantine.leaf,
                &item_relative,
            )?
            .ok_or_else(|| missing(&item_relative))?;
            let actual = captured.hash()?;
            let identity = captured.id;
            drop(captured);
            if !actual.eq_ignore_ascii_case(&self.expected_sha256) {
                // Bytes drifted between the caller's hash and our capture.
                self.restore_captured_object()
            } else if identity != expected {
                // The name was substituted with a different object (identical
                // bytes, different identity): restore the captured original and
                // report the substitution.
                self.restore_substituted()
            } else {
                // Verified: delete only this object.
                imp::remove_entry(
                    self.quarantine.handle(self.root),
                    &self.quarantine.leaf,
                    &item_relative,
                )?;
                self.captured = false;
                self.discard_quarantine_dir();
                Ok(VerifiedRemoval::Removed)
            }
        }
    }

    /// Restore the captured object to its original name, reporting the
    /// outcome as `Modified` or `NotRegular` (the captured object was kept).
    fn restore_captured_object(&mut self) -> Result<VerifiedRemoval> {
        if self.restore_inner()? {
            self.captured = false;
            let kind = imp::classify(
                self.original_parent.handle(self.root),
                &self.original_parent.leaf,
                self.original,
            )?;
            Ok(if kind == Some(EntryKind::File) {
                VerifiedRemoval::Modified
            } else {
                VerifiedRemoval::NotRegular
            })
        } else {
            Err(self.recovery_error("the captured entry changed"))
        }
    }

    /// Restore the captured original after a substitution (a different object
    /// now occupies the name), reporting `Substituted`.
    fn restore_substituted(&mut self) -> Result<VerifiedRemoval> {
        if self.restore_inner()? {
            self.captured = false;
            Ok(VerifiedRemoval::Substituted)
        } else {
            Err(self.recovery_error(
                "its name was substituted while it was being removed and the replacement could \
                 not be restored to the original name",
            ))
        }
    }

    /// Handle a verification/classification failure: restore the captured
    /// object, or leave it in an explicit recoverable state. Never loses it.
    fn restore_or_recover(&mut self, verify_error: &MsvcKitError) -> Result<VerifiedRemoval> {
        if self.restore_inner()? {
            self.captured = false;
            Err(MsvcKitError::Other(verify_error.to_string()))
        } else {
            Err(self.recovery_error(&format!(
                "verification failed ({verify_error}) and the original name is occupied"
            )))
        }
    }

    /// Attempt to restore the captured object to its original name with a
    /// no-replace rename. Returns `true` when restored (quarantine marker and
    /// run directory removed); `false` when the original name is occupied or
    /// the rename is refused — the captured object is preserved in quarantine
    /// with its marker, and no replacement is ever overwritten or deleted.
    fn restore_inner(&mut self) -> Result<bool> {
        match imp::rename_child(
            self.quarantine.handle(self.root),
            &self.quarantine.leaf,
            self.original_parent.handle(self.root),
            &self.original_parent.leaf,
            false,
            self.original,
        ) {
            Ok(()) => {
                self.captured = false;
                let _ = self
                    .root
                    .remove_file(&self.run_relative.join(QUARANTINE_MARKER_NAME));
                self.discard_quarantine_dir();
                Ok(true)
            }
            Err(_) => {
                // The original name is occupied or the rename refused. Never
                // overwrite the replacement, never delete the captured object:
                // keep marker + item under the run directory.
                Ok(false)
            }
        }
    }

    /// Build the error that surfaces a recoverable state with its exact
    /// quarantine location. The captured object and its marker remain on disk.
    fn recovery_error(&self, reason: &str) -> MsvcKitError {
        MsvcKitError::Other(format!(
            "Refusing to delete {:?}: {reason}. The original file was NOT deleted and is \
             preserved under {:?} with its recovery marker; run a subsequent cleanup to \
             recover it",
            self.original, self.run_relative
        ))
    }

    /// Best-effort removal of the now-empty run directory and its empty parent.
    fn discard_quarantine_dir(&self) {
        let _ = self.root.remove_empty_dir(&self.run_relative);
        if let Some(base) = self.run_relative.parent() {
            let _ = self.root.remove_empty_dir(base);
        }
    }
}

static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn temp_name(relative: &Path) -> OsString {
    let sequence = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    // The temporary name deliberately does not embed the target leaf name:
    // a maximum-length leaf plus a suffix could exceed NAME_MAX. It only
    // needs to be unique inside the pinned parent directory.
    let _ = relative;
    OsString::from(format!(
        ".msvc-kit-tmp-{}-{nonce:016x}-{sequence}",
        std::process::id()
    ))
}

pub(crate) fn missing(path: &Path) -> MsvcKitError {
    MsvcKitError::Other(format!("Refusing to operate on missing path {:?}", path))
}

pub(crate) fn reparse(path: &Path) -> MsvcKitError {
    MsvcKitError::Other(format!("Refusing to traverse reparse point at {:?}", path))
}

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(all(not(unix), not(windows)))]
#[path = "unsupported.rs"]
mod imp;

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a directory reparse point. Windows uses a junction (`mklink /J`,
    /// no elevation required); Unix uses a symlink.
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

    /// The core race-resistance proof: the destination parent handle is pinned
    /// before the hook runs; replacing a component of the path with a junction
    /// afterwards cannot redirect the write. The file must land in the real
    /// (renamed) directory, never in the junction target.
    #[test]
    fn copy_is_anchored_when_a_parent_component_is_swapped_after_pin() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new("staging")).unwrap();
        secure
            .write_file_atomic(Path::new("staging/source.txt"), b"payload")
            .unwrap();

        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();

        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let result = secure.copy_file_hooked(
            Path::new("staging/source.txt"),
            Path::new("a/b/target.txt"),
            Some(&|| {
                let moved = root_for_hook.join("a-real");
                if std::fs::rename(root_for_hook.join("a"), &moved).is_err() {
                    return Ok(());
                }
                let _ = make_dir_link(&root_for_hook.join("a"), &outside_for_hook);
                Ok(())
            }),
        );

        let swapped = root.join("a").is_symlink();
        if !swapped {
            eprintln!("SKIP: cannot swap the directory for a reparse point");
            return;
        }
        let (hash, _id) = result.expect("the copy must succeed through the pinned handle");
        assert_eq!(
            hash, "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5",
            "unexpected payload hash"
        );
        assert_eq!(
            std::fs::read(root.join("a-real").join("b").join("target.txt")).unwrap(),
            b"payload",
            "the write must land in the real directory pinned before the swap"
        );
        assert!(
            !outside.join("target.txt").exists(),
            "the write must never follow the swapped junction"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep"
        );
    }

    /// A reparse point at the final component is refused, not followed.
    #[test]
    fn classify_and_open_refuse_a_final_reparse_point() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        let link = root.join("link.txt");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(not(any(windows, unix)))]
        let created = false;
        if !created {
            eprintln!("SKIP: cannot create a file symlink");
            return;
        }

        let secure = SecureRoot::open(&root).unwrap();
        let error = secure.classify(Path::new("link.txt")).unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        let error = secure.open_read(Path::new("link.txt")).unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    /// Removing a directory tree must unlink a reparse-point child, never
    /// recurse through it.
    #[test]
    fn remove_dir_all_does_not_follow_reparse_children() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("tree").join("child")).unwrap();
        std::fs::write(root.join("tree").join("child").join("f.txt"), b"x").unwrap();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        if !make_dir_link(&root.join("tree").join("link"), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point");
            return;
        }

        let secure = SecureRoot::open(&root).unwrap();
        secure.remove_dir_all(Path::new("tree")).unwrap();
        assert!(!root.join("tree").exists(), "the tree must be removed");
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep",
            "the reparse target must not be touched"
        );
    }

    /// A captured entry left stranded (marker + item in a quarantine run
    /// directory) must be restored to its original path by `recover_quarantine`,
    /// and the run directory must be cleaned up.
    #[cfg(not(windows))]
    #[test]
    fn recover_quarantine_restores_a_stranded_capture() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir").join("file.txt"), b"payload").unwrap();

        let secure = SecureRoot::open(&root).unwrap();
        // Simulate a crash after capture: the item was renamed into a fresh
        // quarantine run directory and the write-ahead marker was left.
        secure.ensure_dir(Path::new(".msvc-kit")).unwrap();
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        secure.ensure_dir(&base).unwrap();
        let run = base.join("run-0001");
        secure.ensure_dir(&run).unwrap();
        let original = "dir/file.txt";
        let marker = QuarantineMarker {
            schema: QUARANTINE_MARKER_SCHEMA.to_string(),
            original: original.to_string(),
            expected_sha256: "0000".to_string(),
            recorded_at: chrono::Utc::now(),
        };
        secure
            .write_file_atomic(
                &run.join(QUARANTINE_MARKER_NAME),
                &serde_json::to_vec_pretty(&marker).unwrap(),
            )
            .unwrap();
        // Move the file into the quarantine item slot.
        let file_parent = secure
            .walk_parent(Path::new("dir/file.txt"), false)
            .unwrap()
            .unwrap();
        let item_parent = secure
            .walk_parent(&run.join(QUARANTINE_ITEM_NAME), true)
            .unwrap()
            .unwrap();
        imp::rename_child(
            file_parent.handle(&secure),
            &file_parent.leaf,
            item_parent.handle(&secure),
            &item_parent.leaf,
            false,
            Path::new("dir/file.txt"),
        )
        .unwrap();

        assert!(!root.join("dir").join("file.txt").exists(), "captured");
        secure.recover_quarantine().unwrap();
        assert_eq!(
            std::fs::read(root.join("dir").join("file.txt")).unwrap(),
            b"payload",
            "the stranded entry must be restored to its original path"
        );
        assert!(
            !root
                .join(".msvc-kit")
                .join(transaction::CLEAN_QUARANTINE_DIR)
                .exists()
                || secure.list_dir(&base).unwrap().is_empty(),
            "the quarantine run directory must be cleaned up"
        );
    }

    /// A capture that never completed (marker only, no item) must be cleaned
    /// up by recovery without touching anything else.
    #[cfg(not(windows))]
    #[test]
    fn recover_quarantine_cleans_an_incomplete_capture() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new(".msvc-kit")).unwrap();
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        secure.ensure_dir(&base).unwrap();
        let run = base.join("run-0001");
        secure.ensure_dir(&run).unwrap();
        let marker = QuarantineMarker {
            schema: QUARANTINE_MARKER_SCHEMA.to_string(),
            original: "dir/file.txt".to_string(),
            expected_sha256: "0000".to_string(),
            recorded_at: chrono::Utc::now(),
        };
        secure
            .write_file_atomic(
                &run.join(QUARANTINE_MARKER_NAME),
                &serde_json::to_vec_pretty(&marker).unwrap(),
            )
            .unwrap();

        secure.recover_quarantine().unwrap();
        // The marker-only run directory is removed; the quarantine base is
        // either gone (fully cleaned) or empty.
        let leftover: Vec<PathBuf> = match secure.list_dir(&base) {
            Ok(entries) => entries.into_iter().map(|(name, _)| name.into()).collect(),
            Err(_) => Vec::new(),
        };
        assert!(
            leftover.is_empty(),
            "the empty run directory must be removed: {leftover:?}"
        );
    }

    /// When the original name is re-occupied after capture, recovery must NOT
    /// overwrite it (no-replace): the captured entry is preserved in the
    /// quarantine with its marker, and a recovery error is surfaced.
    #[cfg(not(windows))]
    #[test]
    fn recover_quarantine_keeps_a_capture_when_original_is_occupied() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir").join("file.txt"), b"payload").unwrap();

        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new(".msvc-kit")).unwrap();
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        secure.ensure_dir(&base).unwrap();
        let run = base.join("run-0001");
        secure.ensure_dir(&run).unwrap();
        let marker = QuarantineMarker {
            schema: QUARANTINE_MARKER_SCHEMA.to_string(),
            original: "dir/file.txt".to_string(),
            expected_sha256: "0000".to_string(),
            recorded_at: chrono::Utc::now(),
        };
        secure
            .write_file_atomic(
                &run.join(QUARANTINE_MARKER_NAME),
                &serde_json::to_vec_pretty(&marker).unwrap(),
            )
            .unwrap();
        let file_parent = secure
            .walk_parent(Path::new("dir/file.txt"), false)
            .unwrap()
            .unwrap();
        let item_parent = secure
            .walk_parent(&run.join(QUARANTINE_ITEM_NAME), true)
            .unwrap()
            .unwrap();
        imp::rename_child(
            file_parent.handle(&secure),
            &file_parent.leaf,
            item_parent.handle(&secure),
            &item_parent.leaf,
            false,
            Path::new("dir/file.txt"),
        )
        .unwrap();
        // Re-occupy the original name with a DIFFERENT object (the bytes a
        // user may have written in the meantime).
        std::fs::write(root.join("dir").join("file.txt"), b"user-replaced").unwrap();

        let error = secure.recover_quarantine().unwrap_err();
        assert!(
            error.to_string().contains("could not complete"),
            "the occupied original must be surfaced: {error}"
        );
        // The user's replacement is untouched.
        assert_eq!(
            std::fs::read(root.join("dir").join("file.txt")).unwrap(),
            b"user-replaced",
            "the replacement must not be overwritten"
        );
        // The captured original is still preserved under the quarantine.
        let item_relative = run.join(QUARANTINE_ITEM_NAME);
        assert!(
            secure.classify(&item_relative).unwrap().is_some(),
            "the captured object must not be lost"
        );
        assert!(
            secure
                .classify(&run.join(QUARANTINE_MARKER_NAME))
                .unwrap()
                .is_some(),
            "the recovery marker must remain so the object stays recoverable"
        );
    }

    /// A quarantine marker must preserve the exact root-relative path spelling
    /// (Unix is case-sensitive). A capture from a mixed-case path must restore
    /// to that exact path, never a lowercased duplicate, and the marker/run
    /// directory must be cleaned up.
    #[cfg(not(windows))]
    #[test]
    fn recover_quarantine_preserves_mixed_case_original_path() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        let mixed = "VC/Tools/MSVC/14.44/bin/Hostx64/cl.exe";
        let mixed_path = Path::new(mixed);
        std::fs::create_dir_all(root.join(mixed_path.parent().unwrap())).unwrap();
        std::fs::write(root.join(mixed_path), b"payload").unwrap();

        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new(".msvc-kit")).unwrap();
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        secure.ensure_dir(&base).unwrap();
        let run = base.join("run-0001");
        secure.ensure_dir(&run).unwrap();
        let marker = QuarantineMarker {
            schema: QUARANTINE_MARKER_SCHEMA.to_string(),
            original: mixed.to_string(),
            expected_sha256: "0000".to_string(),
            recorded_at: chrono::Utc::now(),
        };
        secure
            .write_file_atomic(
                &run.join(QUARANTINE_MARKER_NAME),
                &serde_json::to_vec_pretty(&marker).unwrap(),
            )
            .unwrap();
        let file_parent = secure.walk_parent(mixed_path, false).unwrap().unwrap();
        let item_parent = secure
            .walk_parent(&run.join(QUARANTINE_ITEM_NAME), true)
            .unwrap()
            .unwrap();
        imp::rename_child(
            file_parent.handle(&secure),
            &file_parent.leaf,
            item_parent.handle(&secure),
            &item_parent.leaf,
            false,
            mixed_path,
        )
        .unwrap();
        assert!(!root.join(mixed_path).exists(), "captured");

        secure.recover_quarantine().unwrap();
        assert_eq!(
            std::fs::read(root.join(mixed_path)).unwrap(),
            b"payload",
            "must restore to the exact mixed-case path"
        );
        let lower = mixed.to_lowercase();
        assert_ne!(lower, mixed, "test path must be genuinely mixed-case");
        assert!(
            !root.join(lower).exists(),
            "no lowercased duplicate path may be created"
        );
        assert!(
            secure.list_dir(&base).is_err() || secure.list_dir(&base).unwrap().is_empty(),
            "quarantine run directory must be cleaned up"
        );
    }

    /// A marker whose original path escapes the root or uses a non-normal
    /// component is refused — a tampered marker must never redirect recovery.
    #[cfg(not(windows))]
    #[test]
    fn recover_quarantine_rejects_unsafe_marker_path() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new(".msvc-kit")).unwrap();
        let base = Path::new(".msvc-kit").join(transaction::CLEAN_QUARANTINE_DIR);
        secure.ensure_dir(&base).unwrap();

        for unsafe_path in ["../escape.txt", "/abs/path.txt", "dir/../x.txt"] {
            let run = base.join(format!("run-{}", unsafe_path.len()));
            secure.ensure_dir(&run).unwrap();
            let marker = QuarantineMarker {
                schema: QUARANTINE_MARKER_SCHEMA.to_string(),
                original: unsafe_path.to_string(),
                expected_sha256: "0000".to_string(),
                recorded_at: chrono::Utc::now(),
            };
            secure
                .write_file_atomic(
                    &run.join(QUARANTINE_MARKER_NAME),
                    &serde_json::to_vec_pretty(&marker).unwrap(),
                )
                .unwrap();
            // No item is present: recovery reads the marker before deciding,
            // so the unsafe path is rejected instead of the run being cleaned.
            let err = secure.recover_quarantine().unwrap_err();
            assert!(
                err.to_string().contains("unsafe original path"),
                "unsafe marker must be rejected: {err}"
            );
        }
    }
}
