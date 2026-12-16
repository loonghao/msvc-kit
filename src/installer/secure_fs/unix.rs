//! Unix backend: descriptor-relative operations only.
//!
//! Every path component is opened with `O_NOFOLLOW | O_DIRECTORY` relative to
//! the directory descriptor opened for its parent, so a component that is (or
//! becomes) a symlink is refused at the moment it is opened, and a descriptor
//! already opened pins the directory object for the subsequent leaf operation.

use super::*;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;

pub(super) struct DirHandle(OwnedFd);

fn plain(error: rustix::io::Errno) -> MsvcKitError {
    MsvcKitError::Io(std::io::Error::from_raw_os_error(error.raw_os_error()))
}

fn dir_error(error: rustix::io::Errno, path: &Path) -> MsvcKitError {
    // `O_NOFOLLOW | O_DIRECTORY` reports a symlink as ENOTDIR on Linux (ELOOP
    // on some other POSIX systems); a regular file in the way reports ENOTDIR
    // too. Both are refused as "not a real directory"; the message mentions
    // the reparse case for diagnostics.
    if error == rustix::io::Errno::LOOP || error == rustix::io::Errno::NOTDIR {
        return MsvcKitError::Other(format!(
            "Refusing non-directory or reparse point at {:?}",
            path
        ));
    }
    plain(error)
}

// `st_dev`/`st_ino` are 64-bit on Linux but not on every Unix; the casts
// keep this backend portable and are no-ops on Linux.
#[allow(clippy::unnecessary_cast)]
fn stat_id(stat: &rustix::fs::Stat) -> ObjectId {
    ObjectId {
        volume: stat.st_dev as u64,
        id: [stat.st_ino as u64, 0],
    }
}

pub(super) fn open_root(root: &Path) -> Result<DirHandle> {
    let fd = rustix::fs::openat(
        rustix::fs::CWD,
        root,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::LOOP {
            reparse(root)
        } else {
            plain(error)
        }
    })?;
    Ok(DirHandle(fd))
}

pub(super) fn open_dir(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<DirHandle>> {
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    match rustix::fs::openat(
        parent.0.as_fd(),
        name.as_os_str(),
        flags,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(DirHandle(fd))),
        Err(error) if error == rustix::io::Errno::NOENT => Ok(None),
        Err(error) => Err(dir_error(error, path)),
    }
}

pub(super) fn open_dir_required(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<DirHandle> {
    open_dir(parent, name, path)?.ok_or_else(|| missing(path))
}

pub(super) fn create_dir(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    match rustix::fs::mkdirat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::Mode::from_raw_mode(0o755),
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::EXIST => Err(MsvcKitError::Other(format!(
            "Refusing to reuse an existing directory at {:?} for a new transaction workspace",
            path
        ))),
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn create_dir_private(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    match rustix::fs::mkdirat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::Mode::from_raw_mode(0o700),
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::EXIST => Err(MsvcKitError::Other(format!(
            "Refusing to reuse an existing directory at {:?}",
            path
        ))),
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn create_or_open_dir(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<DirHandle> {
    match rustix::fs::mkdirat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::Mode::from_raw_mode(0o755),
    ) {
        Ok(()) => {}
        Err(error) if error == rustix::io::Errno::EXIST => {}
        Err(error) if error == rustix::io::Errno::LOOP => return Err(reparse(path)),
        Err(error) => return Err(plain(error)),
    }
    open_dir_required(parent, name, path)
}

fn open_file(
    parent: &DirHandle,
    name: &OsString,
    flags: rustix::fs::OFlags,
    mode: rustix::fs::Mode,
    path: &Path,
) -> Result<Option<std::fs::File>> {
    // O_NONBLOCK keeps the open of an unexpected FIFO from blocking (it is
    // inert for regular files and directories); O_NOFOLLOW refuses a symlink
    // at the final component. Callers still validate the *opened object* with
    // fstat, because O_NOFOLLOW cannot reject a FIFO or device node.
    let flags = flags
        | rustix::fs::OFlags::CLOEXEC
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::NONBLOCK;
    match rustix::fs::openat(parent.0.as_fd(), name.as_os_str(), flags, mode) {
        Ok(fd) => Ok(Some(std::fs::File::from(fd))),
        Err(error) if error == rustix::io::Errno::NOENT => Ok(None),
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) => Err(plain(error)),
    }
}

/// Reject special files (FIFOs, sockets, device nodes) and directories where
/// an ordinary file is required. This checks the object that was actually
/// opened (`fstat` on the descriptor), never a preceding path lookup.
fn require_regular(file: &std::fs::File, action: &str, path: &Path) -> Result<()> {
    let stat = rustix::fs::fstat(file).map_err(plain)?;
    if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(MsvcKitError::Other(format!(
            "Refusing to {action} {:?}: it is not a regular file",
            path
        )));
    }
    Ok(())
}

pub(super) fn open_file_read(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<SecureFile>> {
    let Some(file) = open_file(
        parent,
        name,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
        path,
    )?
    else {
        return Ok(None);
    };
    let stat = rustix::fs::fstat(&file).map_err(plain)?;
    if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(MsvcKitError::Other(format!(
            "Refusing to read {:?}: it is not a regular file",
            path
        )));
    }
    let id = stat_id(&stat);
    Ok(Some(SecureFile { file, id }))
}

pub(super) fn create_file(parent: &DirHandle, name: &OsString, path: &Path) -> Result<SecureFile> {
    let flags = rustix::fs::OFlags::RDWR
        | rustix::fs::OFlags::CREATE
        | rustix::fs::OFlags::EXCL
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC
        | rustix::fs::OFlags::NONBLOCK;
    match rustix::fs::openat(
        parent.0.as_fd(),
        name.as_os_str(),
        flags,
        rustix::fs::Mode::from_raw_mode(0o644),
    ) {
        Ok(fd) => {
            let file = std::fs::File::from(fd);
            let stat = rustix::fs::fstat(&file).map_err(plain)?;
            let id = stat_id(&stat);
            Ok(SecureFile { file, id })
        }
        // O_EXCL refuses any existing entry, including a symlink (Linux
        // reports that as EEXIST rather than ELOOP). Inspect the existing
        // entry only to produce an accurate diagnostic; the open already
        // failed closed.
        Err(error) if error == rustix::io::Errno::EXIST => match classify(parent, name, path)? {
            Some(EntryKind::Reparse) => Err(reparse(path)),
            _ => Err(MsvcKitError::Other(format!(
                "Refusing to overwrite an existing entry at {:?}",
                path
            ))),
        },
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) if error == rustix::io::Errno::NOENT => Err(missing(path)),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn create_file_replace(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<SecureFile> {
    let flags = rustix::fs::OFlags::RDWR
        | rustix::fs::OFlags::CREATE
        | rustix::fs::OFlags::TRUNC
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC
        | rustix::fs::OFlags::NONBLOCK;
    match rustix::fs::openat(
        parent.0.as_fd(),
        name.as_os_str(),
        flags,
        rustix::fs::Mode::from_raw_mode(0o644),
    ) {
        Ok(fd) => {
            let file = std::fs::File::from(fd);
            let stat = rustix::fs::fstat(&file).map_err(plain)?;
            if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
                return Err(MsvcKitError::Other(format!(
                    "Refusing to replace non-regular file at {:?}",
                    path
                )));
            }
            let id = stat_id(&stat);
            Ok(SecureFile { file, id })
        }
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) if error == rustix::io::Errno::ISDIR => Err(MsvcKitError::Other(format!(
            "Refusing to replace directory at {:?} with a file",
            path
        ))),
        Err(error) if error == rustix::io::Errno::NOENT => Err(missing(path)),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn open_file_append(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<SecureFile> {
    let Some(file) = open_file(
        parent,
        name,
        rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::CREATE | rustix::fs::OFlags::APPEND,
        rustix::fs::Mode::from_raw_mode(0o644),
        path,
    )?
    else {
        return Err(missing(path));
    };
    // A FIFO or device node at the journal path must be rejected, not written
    // to. This is the authoritative check: it inspects the opened object.
    require_regular(&file, "append to", path)?;
    let stat = rustix::fs::fstat(&file).map_err(plain)?;
    let id = stat_id(&stat);
    Ok(SecureFile { file, id })
}

pub(super) fn open_lock_file(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<std::fs::File> {
    let file = open_file(
        parent,
        name,
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CREATE,
        rustix::fs::Mode::from_raw_mode(0o644),
        path,
    )?
    .ok_or_else(|| missing(path))?;
    // A lock file must be an ordinary file: locking a FIFO, socket or device
    // is not a lock and must fail closed.
    require_regular(&file, "lock", path)?;
    Ok(file)
}

/// Whether this platform exposes an atomic "rename only if the destination
/// does not exist" primitive through `rustix`.
///
/// Linux/Android provide `renameat2(..., RENAME_NOREPLACE)` (Linux ≥ 3.15),
/// Apple platforms provide `renamex_np(..., RENAME_EXCL)`, and Redox
/// provides `RENAME_NOREPLACE`. Every other Unix target has no portable
/// equivalent in the dependency set, so the no-replace path fails closed
/// instead of degrading to `renameat` (which silently replaces).
pub(super) const fn supports_atomic_no_replace() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    ))
}

pub(super) fn rename_child(
    from_parent: &DirHandle,
    from_name: &OsString,
    to_parent: &DirHandle,
    to_name: &OsString,
    replace: bool,
    path: &Path,
) -> Result<()> {
    if replace {
        rename_replacing(from_parent, from_name, to_parent, to_name, path)
    } else {
        rename_no_replace(from_parent, from_name, to_parent, to_name, path)
    }
}

fn rename_replacing(
    from_parent: &DirHandle,
    from_name: &OsString,
    to_parent: &DirHandle,
    to_name: &OsString,
    path: &Path,
) -> Result<()> {
    // renameat replaces an existing destination atomically; it never follows a
    // symlink for either final component.
    match rustix::fs::renameat(
        from_parent.0.as_fd(),
        from_name.as_os_str(),
        to_parent.0.as_fd(),
        to_name.as_os_str(),
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error) => Err(plain(error)),
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
))]
fn rename_no_replace(
    from_parent: &DirHandle,
    from_name: &OsString,
    to_parent: &DirHandle,
    to_name: &OsString,
    path: &Path,
) -> Result<()> {
    // Atomic: the kernel compares and inserts the destination entry in one
    // operation, so a destination created between any preceding observation
    // and this call makes the call fail with EEXIST instead of replacing it.
    match rustix::fs::renameat_with(
        from_parent.0.as_fd(),
        from_name.as_os_str(),
        to_parent.0.as_fd(),
        to_name.as_os_str(),
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::EXIST => Err(MsvcKitError::Other(format!(
            "Refusing to rename {:?}: the destination already exists (no-replace rename)",
            path
        ))),
        Err(error) if error == rustix::io::Errno::LOOP => Err(reparse(path)),
        Err(error)
            if error == rustix::io::Errno::INVAL
                || error == rustix::io::Errno::NOSYS
                || error == rustix::io::Errno::OPNOTSUPP =>
        {
            // The kernel or filesystem does not implement the flag. Falling
            // back to renameat would silently replace an existing
            // destination, which is exactly what the no-replace contract
            // forbids, so refuse the operation instead.
            Err(MsvcKitError::Other(format!(
                "Refusing to rename {:?} without replacement: this kernel or filesystem \
                 cannot guarantee an atomic no-replace rename",
                path
            )))
        }
        Err(error) => Err(plain(error)),
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
)))]
fn rename_no_replace(
    _from_parent: &DirHandle,
    _from_name: &OsString,
    _to_parent: &DirHandle,
    _to_name: &OsString,
    path: &Path,
) -> Result<()> {
    // `renameat` would replace an existing destination; implementing
    // no-replace as `stat` + `renameat` would reintroduce a check-then-act
    // race. Fail closed instead of pretending the guarantee holds.
    Err(MsvcKitError::Other(format!(
        "Refusing to rename {:?} without replacement: atomic no-replace rename is not \
         implemented for this Unix target; refusing to fall back to renameat",
        path
    )))
}

pub(super) fn remove_entry(parent: &DirHandle, name: &OsString, _path: &Path) -> Result<()> {
    match rustix::fs::unlinkat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::AtFlags::empty(),
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::NOENT => Ok(()),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn remove_dir(parent: &DirHandle, name: &OsString, _path: &Path) -> Result<()> {
    match rustix::fs::unlinkat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::AtFlags::REMOVEDIR,
    ) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::NOENT => Ok(()),
        Err(error) => Err(plain(error)),
    }
}

pub(super) fn remove_tree(parent: &DirHandle, name: &OsString, path: &Path) -> Result<()> {
    let dir = open_dir(parent, name, path)?.ok_or_else(|| missing(path))?;
    for (child, kind) in list_children(&dir, path)? {
        let child_path = path.join(&child);
        match kind {
            EntryKind::Dir => remove_tree(&dir, &child, &child_path)?,
            // A reparse point is unlinked as the link itself; its target is
            // never touched.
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
    match rustix::fs::statat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(stat) => {
            let kind = rustix::fs::FileType::from_raw_mode(stat.st_mode);
            if kind.is_symlink() {
                Ok(Some(EntryKind::Reparse))
            } else if kind.is_dir() {
                Ok(Some(EntryKind::Dir))
            } else if kind.is_file() {
                Ok(Some(EntryKind::File))
            } else {
                // Sockets, FIFOs and device nodes are not regular files; treat
                // them like reparse points so callers refuse them.
                Ok(Some(EntryKind::Reparse))
            }
        }
        Err(error) if error == rustix::io::Errno::NOENT => Ok(None),
        Err(error) => Err(dir_error(error, path)),
    }
}

pub(super) fn list_children(dir: &DirHandle, path: &Path) -> Result<Vec<(OsString, EntryKind)>> {
    let mut entries = rustix::fs::Dir::read_from(&dir.0).map_err(plain)?;
    let mut out = Vec::new();
    for entry in entries.by_ref() {
        let entry = entry.map_err(plain)?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let name = name.to_os_string();
        // The directory entry type is advisory; statat is authoritative and is
        // what the no-follow policy is based on.
        if let Some(kind) = classify(dir, &name, path)? {
            out.push((name, kind));
        }
    }
    Ok(out)
}

pub(super) fn child_object_id(
    parent: &DirHandle,
    name: &OsString,
    path: &Path,
) -> Result<Option<ObjectId>> {
    match rustix::fs::statat(
        parent.0.as_fd(),
        name.as_os_str(),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(stat) => {
            if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_symlink() {
                return Err(reparse(path));
            }
            Ok(Some(stat_id(&stat)))
        }
        Err(error) if error == rustix::io::Errno::NOENT => Ok(None),
        Err(error) => Err(dir_error(error, path)),
    }
}

#[allow(clippy::unnecessary_cast)]
pub(super) fn file_mode(file: &SecureFile) -> Option<u32> {
    rustix::fs::fstat(&file.file)
        .ok()
        .map(|stat| stat.st_mode as u32 & 0o7777)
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

pub(super) fn copy_mode(mode: Option<u32>, target: &SecureFile) -> Result<()> {
    if let Some(mode) = mode {
        rustix::fs::fchmod(&target.file, rustix::fs::Mode::from_raw_mode(mode)).map_err(plain)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// P1 regression: no-replace rename must fail when the destination exists,
    /// must leave both files untouched, and must not create any extra entry
    /// (the old implementation used `renameat`, which silently replaced).
    #[test]
    fn no_replace_rename_refuses_an_existing_destination() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::write(guard.path().join("source"), b"source-bytes").unwrap();
        std::fs::write(guard.path().join("destination"), b"destination-bytes").unwrap();

        let dir = open_root(guard.path()).unwrap();
        let error = rename_child(
            &dir,
            &OsString::from("source"),
            &dir,
            &OsString::from("destination"),
            false,
            Path::new("destination"),
        )
        .unwrap_err();

        if supports_atomic_no_replace() {
            assert!(error.to_string().contains("already exists"), "{error}");
        } else {
            assert!(
                error
                    .to_string()
                    .contains("not implemented for this Unix target"),
                "{error}"
            );
        }
        assert_eq!(
            std::fs::read(guard.path().join("source")).unwrap(),
            b"source-bytes",
            "the source must not be moved"
        );
        assert_eq!(
            std::fs::read(guard.path().join("destination")).unwrap(),
            b"destination-bytes",
            "the destination must not be overwritten"
        );
        assert_eq!(names(guard.path()), vec!["destination", "source"]);
    }

    /// Replace semantics stay intact: the destination is atomically replaced.
    #[test]
    fn replacing_rename_replaces_the_destination() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::write(guard.path().join("source"), b"source-bytes").unwrap();
        std::fs::write(guard.path().join("destination"), b"destination-bytes").unwrap();

        let dir = open_root(guard.path()).unwrap();
        rename_child(
            &dir,
            &OsString::from("source"),
            &dir,
            &OsString::from("destination"),
            true,
            Path::new("destination"),
        )
        .unwrap();

        assert_eq!(
            std::fs::read(guard.path().join("destination")).unwrap(),
            b"source-bytes"
        );
        assert_eq!(names(guard.path()), vec!["destination"]);
    }

    /// No-replace works across two pinned parent directories too.
    #[test]
    fn no_replace_rename_across_directories_refuses_an_existing_destination() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::create_dir(guard.path().join("from")).unwrap();
        std::fs::create_dir(guard.path().join("to")).unwrap();
        std::fs::write(guard.path().join("from").join("file"), b"new").unwrap();
        std::fs::write(guard.path().join("to").join("file"), b"old").unwrap();

        let from = open_dir_required(
            &open_root(guard.path()).unwrap(),
            &OsString::from("from"),
            Path::new("from"),
        )
        .unwrap();
        let to = open_dir_required(
            &open_root(guard.path()).unwrap(),
            &OsString::from("to"),
            Path::new("to"),
        )
        .unwrap();
        let error = rename_child(
            &from,
            &OsString::from("file"),
            &to,
            &OsString::from("file"),
            false,
            Path::new("to/file"),
        )
        .unwrap_err();

        if supports_atomic_no_replace() {
            assert!(error.to_string().contains("already exists"), "{error}");
        }
        assert_eq!(
            std::fs::read(guard.path().join("from").join("file")).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(guard.path().join("to").join("file")).unwrap(),
            b"old"
        );
    }

    /// Race-oriented: a destination created after the source was opened but
    /// before the rename must make the operation fail atomically.
    #[test]
    fn no_replace_rename_fails_when_the_destination_appears_before_the_call() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::write(guard.path().join("source"), b"source-bytes").unwrap();
        let root = guard.path().to_path_buf();
        let secure = SecureRoot::open(&root).unwrap();
        let hook = move || {
            std::fs::write(root.join("destination"), b"created-after-open").unwrap();
            Ok(())
        };

        let error = secure
            .rename_verified_hooked(
                Path::new("source"),
                Path::new("destination"),
                None,
                Some(&hook),
            )
            .unwrap_err();

        if supports_atomic_no_replace() {
            assert!(error.to_string().contains("already exists"), "{error}");
        } else {
            assert!(
                error
                    .to_string()
                    .contains("not implemented for this Unix target"),
                "{error}"
            );
        }
        assert_eq!(
            std::fs::read(guard.path().join("source")).unwrap(),
            b"source-bytes"
        );
        assert_eq!(
            std::fs::read(guard.path().join("destination")).unwrap(),
            b"created-after-open"
        );
    }

    fn make_fifo(path: &std::path::Path) -> bool {
        std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// A FIFO at the journal path must be rejected by inspecting the opened
    /// object, even when a reader makes the open itself succeed.
    #[test]
    fn journal_append_rejects_a_fifo() {
        let guard = tempfile::tempdir().unwrap();
        let fifo = guard.path().join("journal.jsonl");
        if !make_fifo(&fifo) {
            eprintln!("SKIP: mkfifo is unavailable on this host");
            return;
        }
        // Keep a non-blocking reader open so the append's open() succeeds and
        // the fstat validation is what rejects the FIFO.
        let _reader = rustix::fs::openat(
            rustix::fs::CWD,
            fifo.as_path(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .expect("open FIFO reader");
        let secure = SecureRoot::open(guard.path()).unwrap();

        let error = secure
            .append_file(Path::new("journal.jsonl"), b"event")
            .unwrap_err();
        assert!(
            error.to_string().contains("not a regular file"),
            "unexpected error: {error}"
        );
    }

    /// A FIFO at the lock path must be rejected: locking a FIFO is not a lock.
    #[test]
    fn lock_file_rejects_a_fifo() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::create_dir(guard.path().join(".msvc-kit")).unwrap();
        let fifo = guard.path().join(".msvc-kit").join("installation.lock");
        if !make_fifo(&fifo) {
            eprintln!("SKIP: mkfifo is unavailable on this host");
            return;
        }
        let secure = SecureRoot::open(guard.path()).unwrap();

        let error = secure
            .open_lock_file(&Path::new(".msvc-kit").join("installation.lock"))
            .unwrap_err();
        assert!(
            error.to_string().contains("not a regular file"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn journal_append_rejects_a_directory_and_a_symlink() {
        let guard = tempfile::tempdir().unwrap();
        std::fs::create_dir(guard.path().join("journal.jsonl")).unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, guard.path().join("link.jsonl")).unwrap();
        let secure = SecureRoot::open(guard.path()).unwrap();

        assert!(secure
            .append_file(Path::new("journal.jsonl"), b"event")
            .is_err());
        let error = secure
            .append_file(Path::new("link.jsonl"), b"event")
            .unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn append_and_lock_still_work_for_regular_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = tempfile::tempdir().unwrap();
        let secure = SecureRoot::open(guard.path()).unwrap();
        secure
            .append_file(Path::new("journal.jsonl"), b"one\n")
            .unwrap();
        secure
            .append_file(Path::new("journal.jsonl"), b"two\n")
            .unwrap();
        assert_eq!(
            std::fs::read(guard.path().join("journal.jsonl")).unwrap(),
            b"one\ntwo\n"
        );
        let mode = std::fs::metadata(guard.path().join("journal.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o600,
            0o600,
            "the journal must be readable/writable by its owner"
        );

        let lock = secure
            .open_lock_file(&Path::new(".msvc-kit").join("installation.lock"))
            .unwrap();
        lock.lock().unwrap();
        lock.unlock().unwrap();
        assert!(guard
            .path()
            .join(".msvc-kit")
            .join("installation.lock")
            .is_file());
    }

    #[test]
    fn journal_append_rejects_a_device_node_when_one_can_be_created() {
        let guard = tempfile::tempdir().unwrap();
        let device = guard.path().join("journal.jsonl");
        let created = std::process::Command::new("mknod")
            .arg(&device)
            .args(["c", "1", "3"])
            .status()
            .is_ok_and(|status| status.success());
        if !created {
            eprintln!("SKIP: creating a device node requires privileges on this host");
            return;
        }
        let secure = SecureRoot::open(guard.path()).unwrap();
        let error = secure
            .append_file(Path::new("journal.jsonl"), b"event")
            .unwrap_err();
        assert!(
            error.to_string().contains("not a regular file"),
            "unexpected error: {error}"
        );
    }
}
