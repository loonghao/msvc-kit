//! Short-path staging for MSI administrative extraction.
//!
//! `msiexec /a` builds every output path itself and writes through the Win32
//! `MAX_PATH` limit (260 characters). Windows SDK 28000 ships Reference/WinMD
//! paths of ~200 characters; adding the transaction workspace prefix
//! (`.msvc-kit/transactions/<id>/packages/<package>`) pushes those files past
//! the limit and the MSI aborts with the generic 1603 (the verbose log names
//! `Error 1304: Error writing to file ...`).
//!
//! MSI payloads are therefore extracted into a short per-extraction workspace
//! under the user temp directory, then imported into the transaction staging
//! directory through [`SecureRoot`]. The import is handle-anchored and copies
//! bytes without going through a path that can be redirected by a junction in
//! the install root, so the transaction guarantees are unchanged; only the
//! external `msiexec` write target is shorter.
//!
//! The workspace name is deliberately tiny (`m` plus the `tempfile` random
//! suffix) so that even a long `%TEMP%` leaves enough room for the SDK's
//! deepest paths.
//!
//! # Threat assumptions
//!
//! The workspace lives outside the install root because `msiexec` cannot be
//! handle-anchored and enforces the 260-character `MAX_PATH` limit. It is
//! therefore **not** treated as trusted:
//!
//! - creation uses `tempfile` (an exclusively created, random name), so a
//!   pre-existing entry is never reused;
//! - the extracted tree is read back through [`SecureRoot`]: every directory
//!   is opened relative to its parent handle with no-replace-point semantics,
//!   every file is opened and hashed through a handle, and a reparse point
//!   anywhere in the tree is refused;
//! - cleanup is a handle-anchored recursive delete that unlinks reparse
//!   children instead of following them.
//!
//! Residual assumption: another process running as the same user can write
//! under `%TEMP%`. Such a process can substitute entries or make the import
//! fail, but it cannot redirect the import into the install root (everything
//! written there is created through the pinned destination handles) or make
//! cleanup delete anything outside the workspace (reparse points are refused
//! or unlinked, never followed).

use std::path::Path;

use crate::error::{MsvcKitError, Result};

#[cfg(any(windows, test))]
use super::secure_fs::{EntryKind, SecureRoot};

/// Per-extraction workspace under the user temp directory.
///
/// The workspace's parent directory stays open for the workspace lifetime, so
/// cleanup cannot be redirected by a path substitution under `%TEMP%`.
#[cfg(windows)]
struct Workspace {
    parent: SecureRoot,
    name: std::ffi::OsString,
    path: std::path::PathBuf,
}

#[cfg(windows)]
impl Drop for Workspace {
    fn drop(&mut self) {
        // Handle-anchored: a reparse point planted at the workspace name is
        // unlinked as a link (or refused), never traversed, and the delete
        // cannot escape the opened temp directory.
        if let Err(error) = self.parent.remove_dir_all(Path::new(&self.name)) {
            tracing::warn!(
                "failed to remove the MSI extraction workspace {:?}: {}",
                self.path,
                error
            );
        }
    }
}

#[cfg(windows)]
fn create_workspace() -> Result<Workspace> {
    let temp = std::env::temp_dir();
    // Anchor the temp directory once; cleanup uses this handle, not a path.
    let parent = SecureRoot::open(&temp).map_err(|error| {
        MsvcKitError::Other(format!(
            "cannot open the MSI extraction temp directory {:?}: {error}",
            temp
        ))
    })?;
    // `tempfile` creates the name exclusively with a random suffix, so a
    // concurrent process cannot preseed the workspace with arbitrary content.
    let directory = tempfile::Builder::new()
        .prefix("m")
        .tempdir_in(&temp)
        .map_err(|error| {
            MsvcKitError::Other(format!(
                "could not create a short MSI extraction workspace under {:?}: {error}",
                temp
            ))
        })?;
    let path = directory.keep();
    let name = path
        .file_name()
        .ok_or_else(|| {
            MsvcKitError::Other(format!(
                "MSI extraction workspace has no file name: {:?}",
                path
            ))
        })?
        .to_os_string();
    Ok(Workspace { parent, name, path })
}

/// Extract one MSI payload into a short temp workspace, then import the tree
/// into `destination` (relative to `secure`'s root) through the secure layer.
///
/// `expected_sha256` is the official digest the transaction verified before
/// staging; it is forwarded to the test-only extraction hook so an
/// integration test can prove which digest reached the installer boundary.
/// Production extraction does not re-check it here (the transaction hashed
/// the payload immediately before this call).
///
/// Windows only: on other platforms `msiexec` is not used and `PATH_MAX` does
/// not impose the same 260-character ceiling.
#[cfg(windows)]
pub(crate) async fn extract_msi_into_secure(
    secure: &SecureRoot,
    destination: &Path,
    msi: &Path,
    expected_sha256: Option<&str>,
) -> Result<()> {
    let workspace = create_workspace()?;
    super::extractor::extract_msi_with_progress_and_digest(
        msi,
        &workspace.path,
        super::extractor::inner_progress_enabled(),
        expected_sha256,
    )
    .await?;
    import_extracted_tree(secure, destination, &workspace.path)
}

/// Import an extracted file tree into `destination` through the secure root.
///
/// The source tree lives outside the install root (a temp workspace) and is
/// walked through its own [`SecureRoot`] anchor: directory entries are
/// listed without following reparse points, files are opened through a
/// parent-relative no-follow handle, and every write into the install root is
/// created relative to a pinned destination parent handle. A concurrent
/// process can therefore make the import fail closed, but it cannot make the
/// import read through a junction or write outside the destination tree.
///
/// Existing destination files are truncated and replaced, matching the
/// previous behavior of extracting every payload of a package into the same
/// staging directory.
#[cfg(any(windows, test))]
pub(crate) fn import_extracted_tree(
    secure: &SecureRoot,
    destination: &Path,
    source: &Path,
) -> Result<()> {
    let source_root = SecureRoot::open(source).map_err(|error| {
        MsvcKitError::Other(format!(
            "cannot anchor the MSI extraction output {:?}: {error}",
            source
        ))
    })?;
    import_dir(secure, destination, &source_root, Path::new(""))
}

#[cfg(any(windows, test))]
fn import_dir(
    secure: &SecureRoot,
    destination: &Path,
    source: &SecureRoot,
    prefix: &Path,
) -> Result<()> {
    let mut entries = source.list_dir(prefix)?;
    entries.sort_by_key(|(name, _)| name.clone());

    for (name, kind) in entries {
        let relative = prefix.join(&name);
        match kind {
            EntryKind::Dir => {
                secure.ensure_dir(&destination.join(&relative))?;
                import_dir(secure, destination, source, &relative)?;
            }
            EntryKind::File => {
                let mut input = source.open_read(&relative)?.ok_or_else(|| {
                    MsvcKitError::Other(format!(
                        "MSI extraction output vanished during import: {:?}",
                        relative
                    ))
                })?;
                let mut output = secure.create_file_replacing(&destination.join(&relative))?;
                let mut buffer = vec![0u8; 1024 * 1024];
                loop {
                    let read = input.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    output.write_all(&buffer[..read])?;
                }
                // The staged file is hashed immediately after extraction
                // (G-3); make the bytes visible before the hash so a crash
                // cannot record a partial file as the committed digest.
                output.sync_all()?;
            }
            EntryKind::Reparse => {
                return Err(MsvcKitError::Other(format!(
                    "Refusing MSI extraction output that contains a reparse point: {:?}",
                    relative
                )))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn imports_nested_tree_into_the_secure_root() {
        let root = tempfile::tempdir().unwrap();
        let secure = SecureRoot::open(root.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        let nested = source
            .path()
            .join("Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0");
        write_file(&nested.join("Contract.winmd"), b"winmd-bytes");
        write_file(&nested.join("en/Contract.xml"), b"<xml/>");

        import_extracted_tree(
            &secure,
            Path::new(".msvc-kit/transactions/tx/packages/sdk"),
            source.path(),
        )
        .unwrap();

        let staged = Path::new(".msvc-kit/transactions/tx/packages/sdk");
        assert_eq!(
            secure
                .read_file(&staged.join(
                    "Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0/Contract.winmd"
                ))
                .unwrap()
                .unwrap(),
            b"winmd-bytes".to_vec()
        );
        assert_eq!(
            secure
                .read_file(&staged.join(
                    "Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0/en/Contract.xml"
                ))
                .unwrap()
                .unwrap(),
            b"<xml/>".to_vec()
        );
    }

    #[test]
    fn refuses_reparse_points_in_the_extracted_tree() {
        let root = tempfile::tempdir().unwrap();
        let secure = SecureRoot::open(root.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        let target = source.path().join("target");
        std::fs::create_dir_all(&target).unwrap();

        #[cfg(windows)]
        {
            let link = source.path().join("link");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .status()
                .unwrap();
            if !status.success() {
                eprintln!("SKIP: could not create a junction on this host");
                return;
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, source.path().join("link")).unwrap();
        }

        let error = import_extracted_tree(
            &secure,
            Path::new(".msvc-kit/transactions/tx/packages/sdk"),
            source.path(),
        )
        .unwrap_err();
        assert!(
            format!("{error}").contains("reparse point"),
            "unexpected error: {error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn workspace_is_short_and_removed_on_drop() {
        let workspace = create_workspace().unwrap();
        let name = workspace
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap()
            .to_string();
        assert!(
            name.len() <= 12,
            "workspace name must stay short for MAX_PATH: {name}"
        );
        let path = workspace.path.clone();
        assert!(path.is_dir());
        drop(workspace);
        assert!(!path.exists(), "workspace was not removed");
    }

    #[cfg(windows)]
    #[test]
    fn workspace_cleanup_unlinks_reparse_children_without_following_them() {
        let workspace = create_workspace().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("sentinel.txt"), b"keep").unwrap();
        let link = workspace.path.join("link");
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !created {
            eprintln!("SKIP: could not create a junction on this host");
            return;
        }
        let path = workspace.path.clone();
        drop(workspace);
        assert!(!path.exists(), "the workspace itself must be removed");
        assert_eq!(
            std::fs::read(outside.path().join("sentinel.txt")).unwrap(),
            b"keep",
            "the junction target must not be touched"
        );
    }
}
