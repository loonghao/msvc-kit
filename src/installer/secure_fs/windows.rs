//! Windows backend: handle-relative operations only.
//!
//! `CreateFileW` cannot open an entry relative to a directory handle, and
//! `FILE_FLAG_OPEN_REPARSE_POINT` only protects the final component of a path.
//! `NtCreateFile` with `OBJECT_ATTRIBUTES::RootDirectory` is the only Windows
//! primitive that resolves one component relative to an already-opened
//! directory handle, so each component is opened that way, with
//! `FILE_OPEN_REPARSE_POINT` and an explicit reparse-tag check through the
//! opened handle. Renames and deletes use `NtSetInformationFile` on the opened
//! object, so a later name substitution cannot redirect them.
//!
//! API stability: `NtCreateFile` and `NtSetInformationFile` are NT native
//! system services exported by `ntdll.dll` since the original NT kernel. Their
//! signatures, the structures used here (`OBJECT_ATTRIBUTES`,
//! `IO_STATUS_BLOCK`, `FILE_RENAME_INFORMATION`, `FILE_DISPOSITION_INFORMATION`)
//! and the create dispositions/options have been stable in every supported
//! Windows release; they are what the platform's own runtimes use for
//! handle-relative file work. They are not documented as Win32 API, which is
//! the maintenance cost of this backend: the bindings come from the
//! `windows-sys` WDK module, so no hand-written signature can drift.

use super::*;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, RawHandle};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FileDispositionInformation, FileRenameInformation, NtCreateFile, NtSetInformationFile,
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SHARING_VIOLATION, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileAttributeTagInfo, FileIdBothDirectoryInfo, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandleEx, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_BOTH_DIR_INFO,
    FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const INVALID_HANDLE: HANDLE = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
/// `ERROR_NO_MORE_FILES`: how `GetFileInformationByHandleEx` ends a directory
/// enumeration.
const ERROR_NO_MORE_FILES: i32 = 18;

pub(super) struct DirHandle(HANDLE);

/// Sole owner of one raw NT handle. Every handle returned by `NtCreateFile`
/// or `CreateFileW` is wrapped immediately; `Drop` closes it exactly once.
/// Ownership is only released through [`OwnedHandle::into_raw`], which is
/// used where a `std::fs::File` or `DirHandle` takes over.
struct OwnedHandle(HANDLE);

// `Debug` so `.unwrap()` / `.unwrap_err()` on an `Option<OwnedHandle>` /
// `Result<Option<OwnedHandle>, _>` can format the `Ok` variant in a panic
// message (used by the handle-lifetime tests). It reports only the raw handle
// value; it never dereferences it, so it cannot touch freed memory.
impl std::fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("OwnedHandle")
            .field(&(self.0 as *const core::ffi::c_void))
            .finish()
    }
}

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    /// Transfer ownership out of this guard without closing the handle.
    fn into_raw(self) -> HANDLE {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE {
            // SAFETY: this guard owns the handle and closes it exactly once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

// A HANDLE is a process-wide kernel object reference; this wrapper owns it
// exclusively and never hands it out for concurrent use without `&self`.
unsafe impl Send for DirHandle {}
unsafe impl Sync for DirHandle {}

impl Drop for DirHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE {
            // SAFETY: the handle is owned by this wrapper and is closed exactly
            // once here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn nt_success(status: NTSTATUS) -> bool {
    status >= 0
}

fn status_error(status: NTSTATUS, action: &str, path: &Path) -> MsvcKitError {
    // Decode the statuses callers act on so diagnostics stay actionable; the
    // numeric NTSTATUS is always included for everything else.
    let detail = match status {
        STATUS_SHARING_VIOLATION => " (sharing violation: another process is using the file)",
        STATUS_ACCESS_DENIED => " (access denied)",
        STATUS_FILE_IS_A_DIRECTORY => " (a directory is in the way)",
        _ => "",
    };
    MsvcKitError::Other(format!(
        "{action} failed for {:?}: NTSTATUS 0x{:08X}{detail}",
        path, status as u32
    ))
}

fn wide(name: &OsString) -> Vec<u16> {
    name.encode_wide().collect()
}

/// Issue one `NtCreateFile` relative to `parent`.
fn nt_create(
    parent: &DirHandle,
    name: &OsString,
    desired_access: u32,
    disposition: u32,
    options: u32,
) -> (HANDLE, NTSTATUS) {
    let mut name = wide(name);
    let unicode = UNICODE_STRING {
        Length: (name.len() * 2) as u16,
        MaximumLength: (name.len() * 2) as u16,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.0,
        ObjectName: &unicode,
        Attributes: windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut io_status = IO_STATUS_BLOCK::default();
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: `attributes` points at a live UNICODE_STRING whose buffer
    // (`name`) outlives the call; every optional pointer is null, which the
    // API documents as "not used"; `io_status` and `handle` are live locals.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access,
            &attributes,
            &mut io_status,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            options,
            std::ptr::null(),
            0,
        )
    };
    (handle, status)
}

/// Open an entry for metadata inspection. A directory (including a junction,
/// which is a directory-typed reparse point) needs `FILE_DIRECTORY_FILE` on
/// Windows; retry with it when the first open reports a directory. The retry
/// still uses `FILE_OPEN_REPARSE_POINT`, so the tag check below sees the
/// reparse point itself rather than its target.
fn nt_open_metadata(
    parent: &DirHandle,
    name: &OsString,
    desired_access: u32,
) -> (HANDLE, NTSTATUS) {
    let (handle, status) = nt_create(
        parent,
        name,
        desired_access,
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if status == STATUS_FILE_IS_A_DIRECTORY {
        return nt_create(
            parent,
            name,
            desired_access,
            FILE_OPEN,
            FILE_DIRECTORY_FILE
                | FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT,
        );
    }
    (handle, status)
}

fn tag_of(handle: HANDLE) -> Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `info` is a live buffer of exactly the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(MsvcKitError::Io(std::io::Error::last_os_error()));
    }
    Ok(info)
}

fn standard_of(handle: HANDLE) -> Result<FILE_STANDARD_INFO> {
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: as above, with a FILE_STANDARD_INFO-sized buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(MsvcKitError::Io(std::io::Error::last_os_error()));
    }
    Ok(info)
}

fn id_of(handle: HANDLE) -> Result<ObjectId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: as above, with a FILE_ID_INFO-sized buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(MsvcKitError::Io(std::io::Error::last_os_error()));
    }
    let bytes = info.FileId.Identifier;
    let low = u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
    let high = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
    Ok(ObjectId {
        volume: info.VolumeSerialNumber,
        id: [low, high],
    })
}

fn is_reparse(tag: &FILE_ATTRIBUTE_TAG_INFO) -> bool {
    tag.ReparseTag != 0 || tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn open_dir_handle(path: &Path) -> Result<DirHandle> {
    let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide_path` is NUL-terminated and outlives the call; the other
    // arguments are plain values/null as documented.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_mut_ptr(),
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE {
        return Err(MsvcKitError::Io(std::io::Error::last_os_error()));
    }
    // Own the handle immediately so every early return below closes it.
    let handle = OwnedHandle::new(handle);
    if is_reparse(&tag_of(handle.raw())?) {
        return Err(reparse(path));
    }
    if !standard_of(handle.raw())?.Directory {
        return Err(MsvcKitError::Other(format!(
            "Refusing non-directory install root {:?}",
            path
        )));
    }
    Ok(DirHandle(handle.into_raw()))
}

pub(super) fn open_root(root: &Path) -> Result<DirHandle> {
    open_dir_handle(root)
}

fn open_child_dir(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
    disposition: u32,
) -> Result<Option<DirHandle>> {
    let (handle, status) = nt_create(
        parent,
        name,
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        disposition,
        FILE_DIRECTORY_FILE
            | FILE_OPEN_REPARSE_POINT
            | FILE_OPEN_FOR_BACKUP_INTENT
            | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(None);
        }
        return Err(status_error(status, "opening directory", path));
    }
    let dir = DirHandle(handle);
    if is_reparse(&tag_of(dir.0)?) {
        return Err(reparse(path));
    }
    if !standard_of(dir.0)?.Directory {
        return Err(MsvcKitError::Other(format!(
            "Refusing non-directory at {:?}",
            path
        )));
    }
    Ok(Some(dir))
}

pub(super) fn open_dir(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<DirHandle>> {
    open_child_dir(parent, name, path, FILE_OPEN)
}

pub(super) fn open_dir_required(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<DirHandle> {
    open_dir(parent, name, path)?.ok_or_else(|| missing(path))
}

pub(super) fn create_dir(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    match open_child_dir(parent, name, path, FILE_CREATE) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(missing(path)),
        Err(error) => Err(error),
    }
}

pub(super) fn create_or_open_dir(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<DirHandle> {
    open_child_dir(parent, name, path, FILE_OPEN_IF)?.ok_or_else(|| missing(path))
}

fn open_child_file(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
    desired_access: u32,
    disposition: u32,
    options: u32,
) -> Result<Option<OwnedHandle>> {
    let (handle, status) = nt_create(
        parent,
        name,
        desired_access | SYNCHRONIZE,
        disposition,
        options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status == STATUS_OBJECT_NAME_COLLISION && disposition == FILE_CREATE {
            return Err(MsvcKitError::Other(format!(
                "Refusing to overwrite an existing entry at {:?}",
                path
            )));
        }
        return Err(status_error(status, "opening file", path));
    }
    // Own the handle before any fallible inspection below.
    let handle = OwnedHandle::new(handle);
    if is_reparse(&tag_of(handle.raw())?) {
        return Err(reparse(path));
    }
    if standard_of(handle.raw())?.Directory {
        return Err(MsvcKitError::Other(format!(
            "Refusing to treat directory {:?} as a file",
            path
        )));
    }
    Ok(Some(handle))
}

fn into_secure_file(handle: OwnedHandle) -> Result<SecureFile> {
    // A failure here drops `handle`, which closes it exactly once.
    let id = id_of(handle.raw())?;
    // SAFETY: the guard owns a valid file handle; ownership is transferred to
    // `File`, which closes it exactly once.
    let file = unsafe { std::fs::File::from_raw_handle(handle.into_raw() as RawHandle) };
    Ok(SecureFile { file, id })
}

pub(super) fn open_file_read(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<SecureFile>> {
    match open_child_file(
        parent,
        name,
        path,
        windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )? {
        Some(handle) => Ok(Some(into_secure_file(handle)?)),
        None => Ok(None),
    }
}

pub(super) fn create_file(parent: &DirHandle, name: &OsString, path: &Path) -> Result<SecureFile> {
    let handle = open_child_file(
        parent,
        name,
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )?
    .ok_or_else(|| missing(path))?;
    into_secure_file(handle)
}

pub(super) fn create_file_replace(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<SecureFile> {
    // `FILE_OVERWRITE_IF` combined with `FILE_OPEN_REPARSE_POINT` can still
    // resolve through an existing file symlink on some Windows versions. Open
    // the existing entry as itself first (the tag check in `open_child_file`
    // refuses a reparse point), then truncate the opened handle. When the
    // entry does not exist, create it with FILE_CREATE, which fails closed if
    // anything appears in between.
    let existing = open_child_file(
        parent,
        name,
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )?;
    if let Some(handle) = existing {
        let mut file = into_secure_file(handle)?;
        file.file.set_len(0)?;
        use std::io::{Seek as _, SeekFrom};
        file.file.seek(SeekFrom::Start(0))?;
        return Ok(file);
    }
    let handle = open_child_file(
        parent,
        name,
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )?
    .ok_or_else(|| missing(path))?;
    into_secure_file(handle)
}

pub(super) fn open_file_append(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<SecureFile> {
    let handle = open_child_file(
        parent,
        name,
        path,
        FILE_APPEND_DATA | FILE_GENERIC_READ,
        FILE_OPEN_IF,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )?
    .ok_or_else(|| missing(path))?;
    into_secure_file(handle)
}

pub(super) fn open_lock_file(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<std::fs::File> {
    let handle = open_child_file(
        parent,
        name,
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        FILE_OPEN_IF,
        FILE_NON_DIRECTORY_FILE,
    )?
    .ok_or_else(|| missing(path))?;
    // SAFETY: ownership of the handle is transferred to `File`.
    // SAFETY: ownership of the guard's handle is transferred to `File`.
    Ok(unsafe { std::fs::File::from_raw_handle(handle.into_raw() as RawHandle) })
}

/// `FILE_RENAME_INFORMATION` with its flexible `FileName` array. The layout is
/// the documented one; the array offset is taken with `offset_of!` so 32-bit
/// and 64-bit builds both lay the buffer out correctly.
#[repr(C)]
struct RenameInfo {
    replace_if_exists: u32,
    root_directory: HANDLE,
    file_name_length: u32,
    file_name: [u16; 1],
}

pub(super) fn rename_child(
    from_parent: &DirHandle,
    from_name: &OsString,
    to_parent: &DirHandle,
    to_name: &OsString,
    replace: bool,
    path: &Path,
) -> Result<()> {
    // Open the source object itself (not its name) with DELETE access, and
    // refuse it unless it is a real regular file.
    let source = open_child_file(
        from_parent,
        from_name,
        path,
        DELETE | FILE_READ_ATTRIBUTES | FILE_GENERIC_READ,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
    )?
    .ok_or_else(|| missing(path))?;

    let target_name = wide(to_name);
    let name_bytes = target_name.len() * 2;
    let header = std::mem::size_of::<RenameInfo>();
    let buffer_bytes = header + name_bytes;
    // Back the buffer with `usize` words so its base is pointer-aligned; the
    // kernel expects a properly aligned FILE_RENAME_INFORMATION.
    let words = buffer_bytes.div_ceil(std::mem::size_of::<usize>());
    let mut buffer = vec![0usize; words];
    let buffer_ptr = buffer.as_mut_ptr() as *mut u8;
    let info = RenameInfo {
        replace_if_exists: u32::from(replace),
        root_directory: to_parent.0,
        file_name_length: name_bytes as u32,
        file_name: [0],
    };
    // SAFETY: `buffer` is at least as large as the fixed header plus the name;
    // the header is copied to offset 0 and the UTF-16 name to the documented
    // `FileName` offset.
    unsafe {
        std::ptr::copy_nonoverlapping(
            &info as *const RenameInfo as *const u8,
            buffer_ptr,
            std::mem::size_of::<RenameInfo>(),
        );
        std::ptr::copy_nonoverlapping(
            target_name.as_ptr() as *const u8,
            buffer_ptr.add(std::mem::offset_of!(RenameInfo, file_name)),
            name_bytes,
        );
    }
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: `source` is a valid handle opened with DELETE access; the buffer
    // holds a correctly laid out, pointer-aligned FILE_RENAME_INFORMATION.
    let status = unsafe {
        NtSetInformationFile(
            source.raw(),
            &mut io_status,
            buffer_ptr as *const core::ffi::c_void,
            buffer_bytes as u32,
            FileRenameInformation,
        )
    };
    // Drop closes the source handle exactly once.
    drop(source);
    if !nt_success(status) {
        return Err(status_error(status, "renaming", path));
    }
    Ok(())
}

/// Open the object itself, verify it through that handle, then delete exactly
/// that handle. A name substitution after the open cannot redirect the delete.
pub(super) fn remove_verified(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
    expected: ObjectId,
    expected_sha256: &str,
) -> Result<VerifiedRemoval> {
    let (handle, status) = nt_create(
        parent,
        name,
        FILE_GENERIC_READ | DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(VerifiedRemoval::Missing);
        }
        if status == STATUS_FILE_IS_A_DIRECTORY {
            return Ok(VerifiedRemoval::NotRegular);
        }
        return Err(status_error(status, "opening for verified delete", path));
    }
    let handle = OwnedHandle::new(handle);
    if is_reparse(&tag_of(handle.raw())?) {
        return Ok(VerifiedRemoval::NotRegular);
    }
    if standard_of(handle.raw())?.Directory {
        return Ok(VerifiedRemoval::NotRegular);
    }
    let id = id_of(handle.raw())?;
    // SAFETY: `handle` owns a valid file handle; ownership is transferred to
    // `File`, which keeps it open (and closes it exactly once) for the rest of
    // this function.
    let file = unsafe { std::fs::File::from_raw_handle(handle.into_raw() as RawHandle) };
    let mut verified = SecureFile { file, id };
    let actual = verified.hash()?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Ok(VerifiedRemoval::Modified);
    }
    if verified.id != expected {
        return Ok(VerifiedRemoval::Substituted);
    }
    let disposition =
        windows_sys::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: the handle is valid and opened with DELETE access; the buffer
    // matches the information class. Deleting through this handle targets the
    // exact object that was hashed, not a later name resolution.
    let status = unsafe {
        NtSetInformationFile(
            verified.file.as_raw_handle() as HANDLE,
            &mut io_status,
            &disposition as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&disposition) as u32,
            FileDispositionInformation,
        )
    };
    // Drop closes the handle, which completes the delete.
    drop(verified);
    if !nt_success(status) {
        return Err(status_error(status, "deleting", path));
    }
    Ok(VerifiedRemoval::Removed)
}

pub(super) fn remove_entry(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    // Open whatever stands at the name without following it: a reparse point is
    // opened as itself, so the delete removes the link and never its target.
    let (handle, status) =
        nt_open_metadata(parent, name, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE);
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(());
        }
        return Err(status_error(status, "opening for delete", path));
    }
    // Own the handle immediately: every early return below closes it.
    let handle = OwnedHandle::new(handle);
    let tag = tag_of(handle.raw())?;
    if !is_reparse(&tag) && standard_of(handle.raw())?.Directory {
        return Err(MsvcKitError::Io(std::io::Error::other(format!(
            "refusing to unlink directory {:?} as a file",
            path
        ))));
    }
    let disposition =
        windows_sys::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: `handle` is valid; the buffer matches the information class.
    let status = unsafe {
        NtSetInformationFile(
            handle.raw(),
            &mut io_status,
            &disposition as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&disposition) as u32,
            FileDispositionInformation,
        )
    };
    // Closing completes the delete-on-close request.
    drop(handle);
    if !nt_success(status) {
        return Err(status_error(status, "deleting", path));
    }
    Ok(())
}

pub(super) fn remove_dir(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    // `FileDispositionInformation` requires DELETE access on the handle; a
    // read-only directory handle would fail with STATUS_ACCESS_DENIED.
    let (handle, status) = nt_create(
        parent,
        name,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        FILE_DIRECTORY_FILE
            | FILE_OPEN_REPARSE_POINT
            | FILE_OPEN_FOR_BACKUP_INTENT
            | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(());
        }
        return Err(status_error(status, "removing directory", path));
    }
    let dir = DirHandle(handle);
    if is_reparse(&tag_of(dir.0)?) {
        return Err(reparse(path));
    }
    let disposition =
        windows_sys::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: `dir.0` is a valid directory handle opened with DELETE access;
    // the buffer matches the information class.
    let status = unsafe {
        NtSetInformationFile(
            dir.0,
            &mut io_status,
            &disposition as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&disposition) as u32,
            FileDispositionInformation,
        )
    };
    if !nt_success(status) {
        return Err(status_error(status, "removing directory", path));
    }
    drop(dir);
    Ok(())
}

pub(super) fn remove_tree(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    let dir = open_dir(parent, name, path)?.ok_or_else(|| missing(path))?;
    for (child, kind) in list_children(&dir, path)? {
        let child_path = path.join(&child);
        match kind {
            EntryKind::Dir => remove_tree(&dir, &child, &child_path)?,
            EntryKind::File | EntryKind::Reparse => remove_entry(&dir, &child, &child_path)?,
        }
    }
    drop(dir);
    remove_dir(parent, name, path)
}

pub(super) fn classify(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<EntryKind>> {
    let (handle, status) = nt_open_metadata(parent, name, FILE_READ_ATTRIBUTES | SYNCHRONIZE);
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(None);
        }
        return Err(status_error(status, "inspecting", path));
    }
    // Own the handle immediately: both metadata calls below can fail and must
    // not leak it.
    let handle = OwnedHandle::new(handle);
    let reparse = is_reparse(&tag_of(handle.raw())?);
    let directory = !reparse && standard_of(handle.raw())?.Directory;
    if reparse {
        Ok(Some(EntryKind::Reparse))
    } else if directory {
        Ok(Some(EntryKind::Dir))
    } else {
        Ok(Some(EntryKind::File))
    }
}

pub(super) fn list_children(dir: &DirHandle, _path: &Path) -> Result<Vec<(OsString, EntryKind)>> {
    let mut out = Vec::new();
    // `usize` words keep the base pointer-aligned for FILE_ID_BOTH_DIR_INFO.
    let mut buffer = vec![0usize; 64 * 1024 / std::mem::size_of::<usize>()];
    let buffer_bytes = buffer.len() * std::mem::size_of::<usize>();
    let buffer_ptr = buffer.as_mut_ptr() as *mut u8;
    loop {
        // SAFETY: the buffer is live and exactly `buffer_bytes` long.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.0,
                FileIdBothDirectoryInfo,
                buffer_ptr as *mut core::ffi::c_void,
                buffer_bytes as u32,
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                break;
            }
            return Err(MsvcKitError::Io(error));
        }
        let mut offset = 0usize;
        loop {
            let name_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            if offset + name_offset > buffer_bytes {
                break;
            }
            // SAFETY: the fixed part is read unaligned from within the buffer;
            // records are chained by NextEntryOffset and bounds-checked below.
            let info: FILE_ID_BOTH_DIR_INFO = unsafe {
                std::ptr::read_unaligned(buffer_ptr.add(offset) as *const FILE_ID_BOTH_DIR_INFO)
            };
            let name_len = info.FileNameLength as usize;
            if offset + name_offset + name_len <= buffer_bytes {
                let mut wide = vec![0u16; name_len / 2];
                // SAFETY: the bounds check above proves the name bytes are in
                // the buffer; the copy target is a fresh aligned Vec<u16>.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        buffer_ptr.add(offset + name_offset),
                        wide.as_mut_ptr() as *mut u8,
                        name_len,
                    );
                }
                let name = OsString::from_wide(&wide);
                if name != "." && name != ".." {
                    let kind = if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        EntryKind::Reparse
                    } else if info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    };
                    out.push((name, kind));
                }
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
            if offset >= buffer_bytes {
                break;
            }
        }
    }
    Ok(out)
}

pub(super) fn child_object_id(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<ObjectId>> {
    let (handle, status) = nt_open_metadata(parent, name, FILE_READ_ATTRIBUTES | SYNCHRONIZE);
    if !nt_success(status) {
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Ok(None);
        }
        return Err(status_error(status, "inspecting", path));
    }
    // Own the handle immediately: both inspections below can fail and must not
    // leak it.
    let handle = OwnedHandle::new(handle);
    if is_reparse(&tag_of(handle.raw())?) {
        return Err(reparse(path));
    }
    let id = id_of(handle.raw())?;
    Ok(Some(id))
}

pub(super) fn file_mode(_file: &SecureFile) -> Option<u32> {
    // Windows access is ACL-based; MSVC payload files carry no meaningful mode
    // bits to preserve.
    None
}

pub(super) fn copy_contents(source: &mut SecureFile, target: &mut SecureFile) -> Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    source.file.seek(SeekFrom::Start(0))?;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = source.file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.file.write_all(&buffer[..read])?;
    }
    Ok(())
}

pub(super) fn copy_mode(_mode: Option<u32>, _target: &SecureFile) -> Result<()> {
    Ok(())
}

#[cfg(all(test, windows))]
mod lifetime_tests {
    use super::*;

    /// Every early-return path in `open_child_file` must release the handle it
    /// acquired. We prove this by making the metadata inspection fail after a
    /// successful open and asserting the OS handle is closed (so the file can
    /// be deleted).
    #[test]
    fn open_child_file_releases_handle_when_metadata_inspection_fails() {
        let guard = tempfile::tempdir().unwrap();
        // The handle must be opened first (so it is genuinely owned), then the
        // post-open `standard_of(...).Directory` check (windows.rs:413) is the
        // early return we exercise. Passing FILE_NON_DIRECTORY_FILE would make
        // the *open* itself fail in the kernel with STATUS_OBJECT_TYPE_MISMATCH
        // before any handle is acquired, so the Directory check — and the
        // handle-close-on-error this test proves — would never run. Open the
        // directory without that flag; the function then refuses to treat it as
        // a file and drops the owned handle.
        std::fs::create_dir(guard.path().join("dir")).unwrap();
        let parent = open_root(guard.path()).unwrap();

        let error = open_child_file(
            &parent,
            &OsString::from("dir"),
            Path::new("dir"),
            FILE_GENERIC_READ,
            FILE_OPEN,
            0,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("as a file"),
            "unexpected error: {error}"
        );
        // If the handle leaked, the directory would remain locked and this
        // remove would fail with access denied.
        std::fs::remove_dir(guard.path().join("dir")).unwrap();
    }

    /// A reparse point at the final component must close its handle on the
    /// error path, not leak it.
    #[test]
    fn open_child_file_releases_handle_for_a_reparse_point() {
        let guard = tempfile::tempdir().unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"x").unwrap();
        let link = guard.path().join("link.txt");
        let created = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
        if !created {
            eprintln!("SKIP: cannot create a file symlink on this host");
            return;
        }
        let parent = open_root(guard.path()).unwrap();
        let error = open_child_file(
            &parent,
            &OsString::from("link.txt"),
            Path::new("link.txt"),
            FILE_GENERIC_READ,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("reparse point"),
            "unexpected error: {error}"
        );
        std::fs::remove_file(&link).unwrap();
    }

    /// `remove_verified` must not leak the handle it opened for verification
    /// when the digest does not match (the Modified path).
    #[test]
    fn remove_verified_releases_handle_on_modified() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::write(guard.path().join("file.txt"), b"original").unwrap();
        let parent = open_root(guard.path()).unwrap();
        let (handle, _) = nt_create(
            &parent,
            &OsString::from("file.txt"),
            FILE_GENERIC_READ | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        );
        let id = id_of(handle).unwrap();
        unsafe { CloseHandle(handle) };

        let outcome = remove_verified(
            &parent,
            &OsString::from("file.txt"),
            Path::new("file.txt"),
            id,
            "deadbeef",
        )
        .unwrap();
        assert_eq!(outcome, VerifiedRemoval::Modified);
        // If the handle leaked, deleting the file would fail with sharing
        // violation.
        std::fs::remove_file(guard.path().join("file.txt")).unwrap();
    }
}
