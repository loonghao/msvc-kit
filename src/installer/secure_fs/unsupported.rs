//! Unsupported platforms fail closed.
//!
//! The transaction security contract requires operations that are anchored to
//! directory handles. Rather than silently falling back to path-based
//! `std::fs` mutations (which would reintroduce the TOCTOU window this layer
//! exists to close), every operation reports that the platform cannot provide
//! the guarantee.

use super::*;

pub(super) struct DirHandle;

/// No atomic no-replace rename is implemented for unsupported platforms, so
/// identity-checked deletion fails closed before moving anything.
pub(super) const fn supports_atomic_no_replace() -> bool {
    false
}

fn unsupported() -> MsvcKitError {
    MsvcKitError::Other(
        "secure filesystem operations are not implemented for this platform; refusing to fall back to path-based operations"
            .to_string(),
    )
}

pub(super) fn open_root(_: &Path) -> Result<DirHandle> {
    Err(unsupported())
}

pub(super) fn open_dir(_: &DirHandle, _: &OsString, _: &Path) -> Result<Option<DirHandle>> {
    Err(unsupported())
}

pub(super) fn open_dir_required(_: &DirHandle, _: &OsString, _: &Path) -> Result<DirHandle> {
    Err(unsupported())
}

pub(super) fn create_dir(_: &DirHandle, _: &OsString, _: &Path) -> Result<()> {
    Err(unsupported())
}

pub(super) fn create_or_open_dir(_: &DirHandle, _: &OsString, _: &Path) -> Result<DirHandle> {
    Err(unsupported())
}

pub(super) fn open_file_read(_: &DirHandle, _: &OsString, _: &Path) -> Result<Option<SecureFile>> {
    Err(unsupported())
}

pub(super) fn create_file(_: &DirHandle, _: &OsString, _: &Path) -> Result<SecureFile> {
    Err(unsupported())
}

pub(super) fn create_file_replace(_: &DirHandle, _: &OsString, _: &Path) -> Result<SecureFile> {
    Err(unsupported())
}

pub(super) fn open_file_append(_: &DirHandle, _: &OsString, _: &Path) -> Result<SecureFile> {
    Err(unsupported())
}

pub(super) fn open_lock_file(_: &DirHandle, _: &OsString, _: &Path) -> Result<std::fs::File> {
    Err(unsupported())
}

pub(super) fn rename_child(
    _: &DirHandle,
    _: &OsString,
    _: &DirHandle,
    _: &OsString,
    _: bool,
    _: &Path,
) -> Result<()> {
    Err(unsupported())
}

pub(super) fn remove_entry(_: &DirHandle, _: &OsString, _: &Path) -> Result<()> {
    Err(unsupported())
}

pub(super) fn remove_dir(_: &DirHandle, _: &OsString, _: &Path) -> Result<()> {
    Err(unsupported())
}

pub(super) fn remove_tree(_: &DirHandle, _: &OsString, _: &Path) -> Result<()> {
    Err(unsupported())
}

pub(super) fn classify(_: &DirHandle, _: &OsString, _: &Path) -> Result<Option<EntryKind>> {
    Err(unsupported())
}

pub(super) fn list_children(_: &DirHandle, _: &Path) -> Result<Vec<(OsString, EntryKind)>> {
    Err(unsupported())
}

pub(super) fn child_object_id(_: &DirHandle, _: &OsString, _: &Path) -> Result<Option<ObjectId>> {
    Err(unsupported())
}

pub(super) fn file_mode(_: &SecureFile) -> Option<u32> {
    None
}

pub(super) fn copy_contents(_: &mut SecureFile, _: &mut SecureFile) -> Result<()> {
    Err(unsupported())
}

pub(super) fn copy_mode(_: Option<u32>, _: &SecureFile) -> Result<()> {
    Err(unsupported())
}
