# Secure filesystem audit — install transactions (PR #219)

This document records the filesystem security audit of the staged installer
transaction code and the design, implementation and evidence for the
handle-anchored rewrite that eliminated the residual check-to-use (TOCTOU)
windows in transaction Create / Replace / backup / Rollback / Recovery.

Scope: `src/installer/transaction.rs`, `src/installer/path_safety.rs`, the
transaction workspace under `.msvc-kit/transactions/`, ownership and installed
manifests, journal and recovery markers, and the extraction/staging code that
feeds the transaction (`src/installer/extractor.rs`, `src/installer/mod.rs`).

## 1. Threat model

An attacker can create, rename, delete and replace **directory entries** inside
the installation root concurrently with an install, transaction, rollback or
recovery operation. They are assumed to be an unprivileged local user with
write access to some directory in the install tree (the same access a normal
user of a shared or portable installation has). They cannot modify kernel
state, mount filesystems, or write outside the directories they control, and
they are not the machine administrator/root.

In scope: a directory component on a mutation path is replaced with a symlink,
junction, mount point, or any other reparse point between the moment the path
was validated and the moment the mutation executes; the mutation then acts on
the attacker-chosen target outside the root.

Out of scope (documented, not defended):

- **File-content attackers** — an attacker who can already modify bytes inside
  the root. Content drift is detected by the hashes recorded in the journal,
  ownership index and installed manifest, and is reported, not prevented.
- **Privileged attackers** — Administrator/root, `CAP_SYS_ADMIN`, mount
  privileges, kernel or filesystem compromise. In particular Unix mount points
  and Windows volume mount points require privileges to create.
- **Ancestors of the configured install root** — the root path is the trust
  anchor chosen by the caller. Everything at or below the root is protected.
- **External installer processes** — Windows Installer (`msiexec`) performs
  MSI administrative extraction by path and is outside our syscall control
  (see §8).
- **Content substitution inside the root** — an attacker who can write inside
  the root can always replace bytes before or after the transaction. The
  transaction's contract is to never *escape* the root, and to fail closed
  when it cannot prove the bytes it recorded are the bytes at the path.

## 2. Security contract

The implementation provides the following guarantees:

1. **No transaction write may escape the configured installation root**
   through a symlink, junction, mount point, or other reparse point,
   including when directory entries are substituted concurrently with the
   operation.
2. **No backup operation may move a file from outside the installation
   root.** The source of a backup rename is resolved and verified through a
   pinned directory handle; the destination backup directory is pinned too.
3. **No rollback or recovery operation may mutate files outside the
   installation root.** Restores, replacements and deletions use the same
   handle-anchored primitives.
4. **Intermediate directory components are protected**, not only final path
   components. Each component is opened relative to its parent's handle with
   no-follow semantics; a reparse point anywhere on the chain is refused.
5. **Validation and mutation are tied to stable handles.** A relative path is
   resolved to directory handles; the leaf mutation is performed relative to
   the pinned parent handle. A validated relative path is never converted
   back into an unprotected absolute path before the mutation.
6. **Unsupported platform behavior fails closed.** Platforms without a
   handle-anchored backend return an explicit error; there is no fallback to
   path-based `std::fs` mutations.
7. **No silent fallback to the old path-based implementation.** The
   transaction and extraction code paths no longer call `std::fs::copy`,
   `std::fs::rename`, `std::fs::remove_file`, `std::fs::remove_dir_all` or
   `std::fs::create_dir_all` for mutations inside the root.
8. **Existing legitimate installation layouts continue to work**: normal
   installs, owned-file replacement, partial-install rollback, crash
   recovery, cache operations, MSI integration and ZIP extraction keep their
   observable behavior (`cargo test` suite).

Explicit non-guarantees: this is not a sandbox. It does not prevent an
attacker with pre-existing write access inside the root from modifying file
contents, nor does it defend against privileged attackers or a compromised
kernel/filesystem. It does not claim to be "race-free" in the abstract — it
claims the specific property that a directory-entry substitution cannot
redirect a transaction mutation outside the root, which the tests exercise
through deterministic injection at the exact boundary.

## 3. Platform implementation details

### 3.1 Unix (`src/installer/secure_fs/unix.rs`)

Built on `rustix` (already in the dependency graph via `tempfile`):
`openat`, `mkdirat`, `renameat`, `unlinkat`, `statat`, `fstat`, `fchmod`,
`Dir::read_from`.

- The root is opened with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
- Every path component is opened with
  `openat(parent_fd, component, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`,
  one component at a time, relative to the handle opened for its parent.
  `O_NOFOLLOW` refuses a symlink at the component being opened; a component
  that is an ordinary file fails `O_DIRECTORY`. A descriptor already opened
  pins the directory object, so a later rename of that name cannot affect
  subsequent operations under it.
- File creation uses
  `openat(parent_fd, leaf, O_RDWR|O_CREAT|O_EXCL|O_NOFOLLOW|O_CLOEXEC, 0644)`.
  `O_EXCL` guarantees an existing entry (including a symlink) is never
  reused or followed.
- Renames use `renameat(src_parent_fd, src_name, dst_parent_fd, dst_name)`;
  both parent descriptors are pinned and `renameat` never follows a symlink
  for either final component.
- Deletions use `unlinkat(parent_fd, name, 0)` (files/reparse entries) and
  `unlinkat(..., AT_REMOVEDIR)` for directories.
- Recursive deletion opens each level with the same no-follow component walk;
  a reparse-point child is unlinked as the link itself and never recursed
  into.
- Directory creation is `mkdirat` + `openat(O_DIRECTORY|O_NOFOLLOW)` per
  component, so each level is verified as a real directory at the moment it
  is created or opened.
- `openat2`/`RESOLVE_BENEATH` was evaluated but is Linux ≥ 5.6 only. The
  component walk provides the same confinement guarantee on every POSIX
  system and needs no feature detection, so the portable walk was chosen.
  No kernel-specific fallback exists.

### 3.2 Windows (`src/installer/secure_fs/windows.rs`)

`CreateFileW` cannot open an entry relative to a directory handle, and
`FILE_FLAG_OPEN_REPARSE_POINT` on a full path only protects the final
component. The only Windows primitive that resolves one component relative to
an opened directory handle is `NtCreateFile` with
`OBJECT_ATTRIBUTES::RootDirectory`; this backend uses it:

- The root is opened with
  `CreateFileW(..., FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)`
  and verified through `GetFileInformationByHandleEx(FileAttributeTagInfo)`
  that `ReparseTag == 0` and that it is a directory.
- Each path component is opened with `NtCreateFile` using
  `RootDirectory = parent_handle`, `FILE_OPEN_REPARSE_POINT`,
  `FILE_DIRECTORY_FILE`, `FILE_OPEN_FOR_BACKUP_INTENT`, and then the opened
  handle is checked with `FileAttributeTagInfo`. `FILE_OPEN_REPARSE_POINT`
  opens a junction/symlink/mount point as itself instead of following it;
  the tag check rejects it. Because the open is relative to the parent
  handle, replacing the parent's name afterwards cannot redirect it.
- File creation uses `NtCreateFile` with `FILE_CREATE` (fails with
  `STATUS_OBJECT_NAME_COLLISION` when anything, including a reparse point,
  already exists) and `FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT`.
- Renames open the source object with `DELETE` access and
  `FILE_OPEN_REPARSE_POINT`, verify the tag, then call
  `NtSetInformationFile(FileRenameInformation)` with `RootDirectory` set to
  the pinned destination directory handle and `ReplaceIfExists` as required.
  The source is the opened file object; the destination is a name relative to
  a pinned directory handle. Neither end can be redirected by name
  substitution.
- Deletes call `NtSetInformationFile(FileDispositionInformation)` on the
  opened object (a reparse point is opened as itself and the delete removes
  the link, never its target).
- Directory enumeration for recursive delete uses
  `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` on the directory
  handle and recurses through `NtCreateFile`-opened child handles.
- **API stability.** `NtCreateFile`, `NtSetInformationFile`,
  `OBJECT_ATTRIBUTES`, `IO_STATUS_BLOCK`, `FILE_RENAME_INFORMATION`,
  `FILE_DISPOSITION_INFORMATION`, the create dispositions and
  `FILE_*` create options are NT native interfaces exported by
  `ntdll.dll`. They have been ABI-stable since the original NT kernel and are
  used by the platform's own runtimes for handle-relative file work. They are
  not documented Win32 API; the bindings come from the `windows-sys` WDK
  module so signatures cannot drift locally. Supported Windows: every
  NT-based release (the project already requires a modern Windows for MSVC
  tooling). Maintenance implication: on new Windows releases, re-run the
  Windows CI job, which exercises the real backend including junctions.
- **Why not stable Win32 only?** `CreateFileW` has no root-directory
  parameter; `SetFileInformationByHandle` covers rename/delete by handle but
  not handle-relative creation. `NtCreateFile` is therefore necessary for
  race-resistant creation, and the same family is used for rename/delete for
  consistency and precise `NTSTATUS` handling.

### 3.3 Other platforms (`src/installer/secure_fs/unsupported.rs`)

Every operation returns an explicit "secure filesystem operations are not
implemented for this platform; refusing to fall back to path-based
operations" error. This is deliberate fail-closed behavior.

## 4. API guarantees and limitations

`SecureRoot` is a crate-private type (`pub(crate) mod secure_fs`) holding an
open handle to the installation root. All paths passed to it are relative to
the root and must consist of normal components only (`..`, `.`, prefixes and
absolute paths are refused).

Guarantees:

- `ensure_dir`, `create_dir`, `create_file`, `copy_file_hooked`,
  `rename_verified_hooked`, `remove_file`, `remove_empty_dir`,
  `remove_dir_all`, `write_file_atomic`, `append_file`, `open_lock_file`,
  `read_file`, `hash_file`, `open_read`, `classify`, `list_dir`,
  `collect_files`, `verify_visible` — each resolves every path component
  through no-follow handle opens from the root and performs the leaf
  operation relative to a pinned parent handle.
- `copy_file_hooked` and `rename_verified_hooked` additionally expose a
  test-only hook that runs after the parent handle(s) are pinned and before
  the mutation. This exists to prove the anchoring property deterministically;
  it performs no validation and cannot turn the operation back into a
  path-based one.
- `verify_visible` re-resolves the path through a fresh no-follow walk and
  compares the object identity (`st_dev`/`st_ino` on Unix,
  `VolumeSerialNumber`/`FileId` on Windows). This is how the transaction
  refuses to record `Committed` when the visible path no longer refers to the
  object it wrote.
- Errors preserve the prior diagnostic style where practical: reparse-point
  refusals contain "reparse point"; missing-path refusals are explicit.

Limitations:

- A directory-entry attacker can still cause a transaction to fail (by
  substituting entries mid-operation); that is the intended fail-closed
  behavior, not a vulnerability.
- The `write_file_atomic` temporary file lives in the same pinned parent
  directory; a hostile actor able to create entries there can cause a
  collision (the operation fails closed) but cannot redirect the write.
- Reading the journal/ownership/manifest through `SecureRoot` refuses a
  reparse point; a hostile actor can therefore deny recovery by planting one
  (recovery reports `needs_recovery`; a human resolves it).

## 5. Operation inventory

| # | Operation | Platform | Old validation | Old mutation | TOCTOU exposure | Current mitigation |
|---|---|---|---|---|---|---|
| 1 | Install new file (Create) | U/W | `check_no_reparse_within` before each write | `std::fs::copy(staging, target)` | Intermediate dir swap after check → write outside | `SecureRoot::copy_file_hooked`: pinned destination parent handle; `O_EXCL`/`FILE_CREATE` leaf; hash read back through the handle; `verify_visible` identity check |
| 2 | Back up replaced file (Replace) | U/W | `current_hash` + `check_no_reparse_within` | `std::fs::rename(target, backup)` | Parent swap → moves outside file into backup | `rename_verified_hooked`: source opened and digest-verified through a handle; source and backup parent handles pinned; `renameat`/`FileRenameInformation` |
| 3 | Install replacement bytes | U/W | repeated `current_hash` | `std::fs::copy(staging, target)` | Same as #1 | Same as #1 |
| 4 | Rollback: delete created file | U/W | `symlink_metadata` + hash | `std::fs::remove_file` | Intermediate swap → deletes outside entry | `classify` + `hash_file` + `remove_file` through pinned parent |
| 5 | Rollback: restore backup (target absent) | U/W | `check_no_reparse` | `std::fs::rename(backup, target)` | Parent swap → moves outside file into root | `rename_verified` (both parents pinned; source identity verified) |
| 6 | Rollback: restore backup (overwrite) | U/W | hash checks | `std::fs::copy(backup, target)` | Same as #4 | Read backup through handle + `write_file_atomic` in pinned parent + `remove_file(backup)` |
| 7 | Rollback: remove ownership index | U/W | `check_no_reparse` | `std::fs::remove_file` | Parent swap | `remove_file` anchored |
| 8 | Rollback: remove installed manifest | U/W | `check_no_reparse` | `std::fs::remove_file` | Parent swap | `remove_file` anchored |
| 9 | Recovery: enumerate transactions | U/W | `read_dir` + check | — | Reads through a planted junction | `SecureRoot::list_dir` / `classify` through handles |
| 10 | Recovery: clean staging/backup dirs | U/W | `check_no_reparse` + `remove_dir_all` | `std::fs::remove_dir_all` | Recursive delete follows junction → deletes outside | `SecureRoot::remove_dir_all`: per-level no-follow walk; reparse children unlinked, never recursed |
| 11 | Directory creation (`.msvc-kit`, tx workspace, target parents, manifests dir) | U/W | `ensure_safe_directory` (check-then-create) | `std::fs::create_dir` / `create_dir_all` | Intermediate swap → dir created outside | `SecureRoot::ensure_dir`/`create_dir`: per-component `mkdirat`/`NtCreateFile` relative to pinned parent |
| 12 | Ownership index read | U/W | `check_no_reparse` + `std::fs::read` | — | Read through junction (integrity of decisions) | `SecureRoot::read_file` no-follow handle |
| 13 | Ownership index write/backup | U/W | check-then-`std::fs::copy`/`atomic_write` | `NamedTempFile::new_in` + `persist` (path rename) | Temp/rename through swapped parent → write outside | `write_file_atomic` (temp + rename relative to pinned parent) + `read_file` |
| 14 | Installed manifest write | U/W | `ensure_safe_directory` + `atomic_write` | `persist` | Same as #13 | `SecureRoot::write_file_atomic` |
| 15 | Journal append | U/W | none (path open) | `OpenOptions::append` | Journal symlink/parent swap → append outside | `SecureRoot::append_file` (`openat` `O_APPEND|O_NOFOLLOW` / `NtCreateFile` `FILE_APPEND_DATA` + tag check) |
| 16 | Recovery marker write | U/W | `check_no_reparse` | `atomic_write` | Same as #13 | `SecureRoot::write_file_atomic` |
| 17 | Installation lock file | U/W | none | `storage::lock_file` (`create_dir_all` + `OpenOptions`) | Lock file/parent swap | `SecureRoot::open_lock_file` from the anchored root |
| 18 | Staging extraction (VSIX/ZIP) | U/W | `check_no_reparse_within` per entry | `create_dir_all` + `File::create` | Intermediate swap → extracted files outside | `extract_vsix_sync_into(anchor)`: dirs/files created relative to the package-dir anchor |
| 19 | Staging extraction (CAB) | U/W | `check_no_reparse_within` per entry | `create_dir_all` + `File::create` | Same as #18 | `extract_cab_sync_into(anchor)` |
| 20 | Staging extraction (MSI) | W | msiexec `TARGETDIR` path | Windows Installer writes by path | **Not anchorable** (external process) | Documented limitation; staged tree is enumerated and hashed through the secure root before commit |
| 21 | Staging enumeration (`collect_files`) | U/W | `read_dir` + `is_dir`/`is_file` (follows links) | — | Enumerates through a junction; stages outside bytes | `SecureRoot::collect_files`: recursive no-follow handles, reparse entries refused |
| 22 | Pruning removal (staging only) | U/W | `std::fs::remove_file` | deletes staged files | Parent swap | `SecureRoot::remove_file` + empty-parent cleanup anchored |
| 23 | Uninstall: enumerate manifests | U/W | `read_dir` + `std::fs::read` | — | Reads through a planted junction | `SecureRoot::list_dir`/`classify_kind`/`read_file` through handles |
| 24 | Uninstall: delete a recorded file | U/W | `symlink_metadata` + hash | `std::fs::remove_file` | File replaced between hash and delete → outside deleted | `remove_verified_hooked`: open+hash through handle; delete exactly that object (Windows disposition / Unix quarantine) |
| 25 | Uninstall: retire manifest | U/W | `std::fs::remove_file` | `std::fs::remove_file` | Parent swap | `SecureRoot::remove_file` anchored |
| 26 | Uninstall: remove empty dirs | U/W | `std::fs::remove_dir` | `std::fs::remove_dir` | Parent swap / follows nothing | `SecureRoot::remove_empty_dir` handle-relative, never recursive |
| 27 | MSI workspace create | W | predictable name + `create_dir` | `std::fs::create_dir` | Pre-seeded/attacker-created entry reused | `tempfile` (exclusive, random) |
| 28 | MSI workspace cleanup | W | `remove_dir_all` | `std::fs::remove_dir_all` | Follows a planted junction → deletes outside | `SecureRoot::remove_dir_all` on the anchored temp dir |
| 29 | MSI source import (walk+read) | W | `read_dir` + `symlink_metadata` + `File::open` | — | Reads through a planted junction | `SecureRoot::list_dir`/`open_read` no-follow; reparse points refused |

`U` = Unix, `W` = Windows.

Other filesystem users were reviewed and left unchanged because they are
outside the transaction boundary: `src/installer/cas.rs` (content-addressed
download cache), `src/downloader/*` (download cache), `src/config/*`,
`src/storage.rs` (generic atomic write for non-transaction state),
`src/install_into_vs/*` (copies an already-built toolchain into a VS
installation; not a transaction). They do not participate in transaction
Create/Replace/rollback/recovery. See §8.

## 6. Race analysis

The security property comes from two facts:

1. **A directory handle pins the directory object, not its name.** On Unix a
   file descriptor opened on a directory continues to refer to that directory
   inode after the name is renamed or replaced. On Windows a `HANDLE` refers
   to the kernel object in the same way. Consequently, opening the parent
   directory once and performing `openat`/`NtCreateFile` relative to it is
   not affected by later substitution of that directory's *name*.
2. **A reparse point is rejected at open time, not by a preceding check.**
   Unix `O_NOFOLLOW`+`O_DIRECTORY` and Windows `FILE_OPEN_REPARSE_POINT` +
   `FileAttributeTagInfo` detect a symlink/junction/mount point as the
   component is opened. There is no window between a separate validation and
   the open: the open *is* the validation.

Therefore:

- A substitution **before** the component is opened makes the open fail
  (ELOOP/ENOTDIR on Unix; `STATUS_REPARSE_POINT_ENCOUNTERED`/tag mismatch on
  Windows). Fail closed.
- A substitution **after** the component's handle was opened leaves the
  handle pointing at the original object; the leaf mutation under it stays
  inside the original directory, which is still part of the installation tree
  (possibly renamed by the attacker, but never outside the root).
- The final component:
  - create with `O_EXCL`/`FILE_CREATE` refuses to reuse any existing entry,
    including a symlink/junction, so a final-component substitution causes a
    clean failure;
  - rename (`renameat`/`FileRenameInformation`) operates on the directory
    entry or the opened file object, never following a final symlink;
  - unlink/delete removes the entry or object itself, never its target;
  - recursive delete unlinks reparse-point children instead of recursing.
- A rename between the install tree and the transaction backup directory is
  same-volume (the backup directory lives under the root), so it is atomic
  and cannot silently degrade into a copy+delete. A cross-volume rename fails
  with `EXDEV`/`STATUS_NOT_SAME_DEVICE`, which is reported as an error.
- Post-mutation **visibility verification** compares the identity of the
  object that was written with a fresh no-follow resolution of the path. If
  the attacker swapped the path during the operation, the transaction fails
  closed and records `needs_recovery` rather than a false `Committed`.

Residual races: see §8.

## 7. Test coverage matrix

| Attack / scenario | Test | Platform |
|---|---|---|
| Create: junction after final pre-write boundary | `create_race_after_parent_pin_fails_closed_without_escape` | U/W |
| Replace: junction after final pre-backup boundary | `replace_race_after_parent_pin_fails_closed_without_escape` | U/W |
| Create: junction before the re-check | `commit_rechecks_target_before_write` | U/W |
| Replace: junction before the re-check | `commit_rechecks_replace_target_before_backup` | U/W |
| Nested intermediate directory replacement | `nested_intermediate_replacement_fails_closed_without_escape` | U/W |
| Final-component symlink substitution | `final_component_symlink_substitution_fails_closed` | U/W (skip if symlinks unavailable) |
| Backup directory substitution | `backup_directory_substitution_fails_closed_without_escape` | U/W |
| Transaction directory substitution | `transaction_directory_substitution_fails_closed_without_escape` | U/W |
| Ownership index path substitution | `ownership_path_substitution_fails_closed` | U/W (skip if symlinks unavailable) |
| Rollback restore race | `rollback_restore_race_fails_closed_without_escape` | U/W |
| Recovery restore race | `recovery_restore_race_fails_closed_without_escape` | U/W |
| Recovery with a junction planted after crash | `recovery_refuses_reparse_point_planted_after_crash` | U/W |
| Primitive: swap after parent handle is pinned (create) | `copy_is_anchored_when_a_parent_component_is_swapped_after_pin` (unit) | U/W |
| Primitive: final reparse point refused | `classify_and_open_refuse_a_final_reparse_point` (unit) | U/W |
| Primitive: recursive delete does not follow reparse children | `remove_dir_all_does_not_follow_reparse_children` (unit) | U/W |
| Junction entry / `.msvc-kit` / `transactions` junction at begin | `transaction_begin_rejects_*` | U/W |
| No-replace rename: existing destination refused, both files intact | `no_replace_rename_refuses_an_existing_destination`, `no_replace_rename_across_directories_refuses_an_existing_destination` | U |
| No-replace rename: destination appears before the call | `no_replace_rename_fails_when_the_destination_appears_before_the_call` | U |
| No-replace rename: replace semantics intact | `replacing_rename_replaces_the_destination` | U |
| Cleanup: file modified after hashing | `removal_keeps_a_file_modified_after_hashing` | U/W |
| Cleanup: file replaced by a symlink after hashing | `removal_keeps_a_file_replaced_by_a_symlink_after_hashing` | U/W (skip if symlinks unavailable) |
| Cleanup: parent swapped after pin | `removal_is_anchored_when_a_parent_is_swapped_after_pin` | U/W (skip if reparse points unavailable) |
| Cleanup: identical-bytes identity substitution | `removal_detects_identity_substitution_with_identical_bytes` | U/W |
| Cleanup: missing / non-regular reporting | `removal_reports_missing_and_non_regular_entries` | U/W |
| Cleanup: manifest path traversal | `clean_reports_manifest_path_traversal_without_touching_outside` | U/W |
| Cleanup: symlinked manifest | `clean_reports_a_symlinked_manifest_without_following_it` | U/W (skip if symlinks unavailable) |
| Cleanup: recorded path is a symlink | `clean_keeps_a_recorded_path_that_is_a_symlink` | U/W (skip if symlinks unavailable) |
| Cleanup: safe empty-directory removal | `clean_removes_only_safe_empty_directories` | U/W |
| Special file: FIFO at journal path | `journal_append_rejects_a_fifo` | U |
| Special file: FIFO at lock path | `lock_file_rejects_a_fifo` | U |
| Special file: directory/symlink at journal path | `journal_append_rejects_a_directory_and_a_symlink` | U |
| Special file: device node | `journal_append_rejects_a_device_node_when_one_can_be_created` | U (skipped with reason if not privileged) |
| Normal append/lock still works | `append_and_lock_still_work_for_regular_files` | U |
| Windows HANDLE lifetime: metadata-failure error path | `open_child_file_releases_handle_when_metadata_inspection_fails` | W |
| Windows HANDLE lifetime: reparse error path | `open_child_file_releases_handle_for_a_reparse_point` | W |
| Windows HANDLE lifetime: modified-digest delete path | `remove_verified_releases_handle_on_modified` | W |
| MSI workspace cleanup does not follow a junction | `workspace_cleanup_unlinks_reparse_children_without_following_them` | W |
| Full lifecycle regression | `transaction_tests` (all) | U/W |

Tests inject substitutions deterministically through the fault hook; no
sleeps or timing are used. Tests that cannot create the required reparse
point on a given host print an explicit `SKIP: ...` message and return; they
are not counted as security coverage on that host (they run on the CI
Windows runner where junctions are available without elevation, and on Linux
where symlinks are always available to the test user).

## 8. Known limitations

1. **MSI administrative extraction is not handle-anchored.** `msiexec /a`
   is an external Windows Installer process that writes to `TARGETDIR` by
   path. We cannot intercept its syscalls. Mitigation: every MSI payload is
   extracted into a short-lived workspace under the user temp directory
   (`%TEMP%\m<8 hex>`) and the extracted tree is imported into the transaction
   staging directory through `SecureRoot` (handle-anchored creates and
   writes, reparse points refused). A redirected MSI extraction can therefore
   only write inside that private temp workspace; it cannot reach the install
   root or the commit path, and the workspace is removed when extraction
   finishes. The workspace is deliberately outside the install root because
   `msiexec` enforces the Win32 260-character `MAX_PATH` limit: the SDK 28000
   `Windows Kits\10\References\...` paths are ~200 characters, so any
   transaction-style prefix under the root pushes them past the limit and
   `msiexec` fails with the generic 1603 (`Error 1304` in its verbose log).
   This remains the one operation in the audit inventory without a full
   handle-anchored guarantee, and it is called out explicitly rather than
   hidden. A `%TEMP%` path longer than roughly 55 characters can still exceed
   `MAX_PATH`; the failure message now includes the `Error 1304` line with
   the offending path.
2. **File-content substitution inside the root** is not prevented; it is
   detected by hashes. An attacker with write access inside the root can
   always rewrite bytes directly.
3. **Privileged attackers** (root/Administrator, mount privileges, kernel or
   filesystem compromise) are out of scope. Unix bind mounts cannot be
   created by unprivileged users; Windows volume mount points are reparse
   points and are refused.
4. **Ancestors of the configured install root** are the caller's trust
   anchor; we validate the root itself and everything below it.
5. **`src/install_into_vs`** copies an already-extracted toolchain into a VS
   installation using `std::fs::copy`/`create_dir_all`. It is outside the
   transaction subsystem and outside this audit's boundary; noted for
   completeness.

## 8a. No-replace rename semantics

`SecureRoot` distinguishes atomic replace from atomic no-replace rename on
both platforms:

| Platform | `replace = true` | `replace = false` |
|---|---|---|
| Linux / Android | `renameat` (atomic replace, never follows a final symlink) | `renameat2(..., RENAME_NOREPLACE)` (Linux ≥ 3.15) |
| Apple | `renameat` | `renamex_np(..., RENAME_EXCL)` |
| Redox | `renameat` | `renameat_with(..., RENAME_NOREPLACE)` |
| Other Unix | `renameat` | **fail closed** — no atomic primitive, no `stat`+`renameat` fallback |
| Windows | `NtSetInformationFile(FileRenameInformation, ReplaceIfExists=true)` | same with `ReplaceIfExists=false` |

A no-replace rename never overwrites an existing destination: the kernel
compares and inserts the destination entry in one operation, so a destination
that appears between any preceding observation and the call makes the call
fail with `EEXIST` (`STATUS_OBJECT_NAME_COLLISION`). A kernel or filesystem
that reports the flag as unsupported (`EINVAL`/`ENOSYS`/`EOPNOTSUPP`) fails
closed rather than degrading to a replacing rename. `write_file_atomic`
(metadata: ownership index, installed manifest, recovery markers) uses the
replacing path because a metadata update is always a full replacement of a
regular file; it refuses to replace a directory, FIFO, device or reparse
point.

## 8b. Maintenance/cleanup security design

`maintenance::clean_installation` (manifest-driven uninstall) is now
handle-anchored:

- The install root is opened through [`SecureRoot`]; every filesystem access
  below it is root-relative and no-follow.
- Installed manifests are enumerated and read through the secure layer (a
  manifest that is a symlink/junction or not a regular file is reported and
  never followed).
- Each recorded file is opened through `SecureRoot::open_read`, hashed
  through that handle, and handed to the new
  `SecureRoot::remove_verified_hooked(relative, identity, sha256, hook)`.
- **Identity-aware deletion.** The object that is deleted is the object whose
  bytes were hashed:
  - **Windows** opens the object itself with `DELETE` access, verifies the
    tag, directory flag, digest and file id through that handle, then deletes
    exactly that handle with `FileDispositionInformation`. A name substitution
    after the open cannot redirect the delete.
  - **Unix** (no delete-by-descriptor primitive) first writes a capture marker
    (`CAPTURE.json`, recording the original path and the verified digest) and
    *then* atomically captures the name into a private `.msvc-kit/clean-quarantine/`
    run directory with a no-replace rename (same filesystem, pinned parent),
    verifies the captured object's digest and identity, and unlinks only that
    object. A modified, substituted, non-regular or missing entry is restored
    to its original name with a no-replace rename and reported as kept, never
    deleted. This is why the no-replace rename primitive is mandatory: it is
    what allows a failed verification to restore the captured entry without
    overwriting whatever replaced it. Platforms without the primitive fail
    closed before anything is moved.
  - **Quarantine is failure-safe (P1).** The write-ahead marker means every
    outcome is recoverable: a crash or I/O error after the marker but before
    the rename leaves a marker-only run directory (cleaned on the next run);
    a crash after the rename leaves marker + item, which `recover_quarantine`
    restores to the original path with a no-replace rename. The original
    `remove_verified_captured` propagated `?` *after* the capture (on
    classify/open/hash/unlink), so any such error stranded the captured object
    in the quarantine with the original name gone. Now a verification failure
    first restores the captured entry (`restore_or_recover`); only when the
    restore itself is impossible (e.g. the original name was re-occupied by a
    different object) is the entry left in the quarantine *with its marker* and
    a recoverable error surfaced. `clean_installation` runs `recover_quarantine`
    before any new deletion so a stranded object is never overwritten.
- Empty-directory cleanup is parent-handle-relative, deepest-first, and never
  recursive; a directory that still contains an unrecorded file (or is a
  shared parent) is left alone.
- Modified files, unrecorded files, symlinks, directories and missing files
  are kept and reported exactly as before; `--all`/component scoping is
  unchanged. The ownership model and the failure semantics, however, were
  **rewritten** (P1) — see §8f.

### 8f. Ownership identity, shared-file survival, and cleanup failure semantics (P1)

Three P1 defects in the cleanup state machine were fixed. They are interlocked,
so they are described together.

**Install-scoped ownership claims.** The v1 ownership index documented
`OwnershipEntry.owners` as "install IDs" but the commit path stored **package
IDs** there, and `drop_owner_entries` filtered `owners` by `install_id` — a
permanent no-op, so claims were never removed and a shared file's real owner
was never identifiable. The index is now `msvc-kit.ownership.v2`: each entry
carries `claims: [{install_id, package_ids}]` plus an `unresolved` flag. A
commit adds/updates **this install's** claim (keyed by transaction id); a clean
drops **this install's** claim and, only when no other install claims the path
and the recorded bytes still match, deletes the file. `package_ids` is retained
inside each claim for provenance, so the historical meaning is not lost.

**v1 → v2 migration.** A v1 index is never reinterpreted as install ownership
(its `owners` are package IDs). On the first load, `migrate_ownership_v1_secure`
reconstructs claims from the installed manifests (the authoritative per-install
record: one claim `{install_id: manifest.install_id, package_ids: file.owners}`
per recorded file). A v1 entry that no manifest covers has an unrecoverable
owner and is marked `unresolved` — protected from deletion until a human
resolves it. Migration never deletes an entry and is its own atomic commit: the
reconstructed v2 index is persisted at load time, so a caller that migrates and
then returns early still leaves a durable v2 index.

**Shared files survive a partial uninstall.** Before any deletion, `clean_one_manifest`
consults the index: if another install still claims the path, the file is kept,
reported in `CleanReport::kept_shared`, and only this install's claim is dropped.
The last claim gone (and bytes matching) is what permits deletion. A file whose
bytes drifted is kept (`kept_modified`) and its claim dropped (the current bytes
are no longer the installer's to own).

**A failed cleanup must not report success.** Each manifest's resolution is
tracked as `ResolvedClean { claims_dropped, ready_to_retire, had_failure }` and
recorded in a per-install cleanup journal
(`.msvc-kit/cleanup/cleanup-<install-id>.json`, `msvc-kit.cleanup.v1`). The
manifest is retired **only** after the ownership-index write succeeds. An
operational failure (I/O error, ownership-write failure, manifest-retirement
failure) or an `unresolved` entry: (a) never retires the manifest, (b) drops
only the claims that resolved safely, (c) records the install in
`CleanReport::incomplete`, and (d) leaves a cleanup journal describing the
partial state. A later clean retries and converges.

Tests: `tests/maintenance_tests.rs` (shared-file survival across installs,
modified/unresolved/missing/failed-file retention, ownership-index write failure
does not report success, manifest-retirement failure reported, v1→v2 claim
reconstruction, orphaned v1 entry marked unresolved) and the Unix quarantine
recovery tests in `secure_fs::tests`.

The race tests at §7 for the transaction primitives extend to the cleanup
boundary: see `maintenance::tests::*` (file replaced between hashing and
deletion, parent directory swapped after pin, identical-bytes identity
substitution, modified/missing/non-regular reporting) and
`tests/maintenance_tests.rs` (path traversal, symlinked manifest, recorded
path that is a symlink, safe empty-directory removal).

## 8c. Journal and lock special-file protections

The Unix append and lock paths previously used `O_NOFOLLOW` (which only
rejects symlinks) but could open a FIFO or device node and append to it or
"lock" it. Now:

- Every file open goes through `open_file`, which sets `O_NOFOLLOW` **and**
  `O_NONBLOCK`, so an unexpected FIFO fails fast instead of blocking the
  open.
- `open_file_append` and `open_lock_file` validate the **opened object** with
  `fstat` and reject anything that is not a regular file (FIFO, socket,
  device, directory). This is the authoritative check; `symlink_metadata`
  before the open is not used as a substitute.
- `write_file_atomic` refuses to replace a non-regular entry.
- Windows rejects a directory through `FILE_NON_DIRECTORY_FILE` and a reparse
  point through the tag check on the opened handle; a FIFO or device has no
  meaning as a Windows file object and is covered by the same regular-file
  validation when it exists.
- Newly created files keep the intended permissions (`0o644` on Unix; the
  Windows ACL is inherited from the parent directory).
- Tests: FIFO at the journal path, FIFO at the lock path, directory and
  symlink at the journal path, device node where privileges permit (skipped
  with an explicit reason otherwise), and normal append/lock still working.

## 8d. Windows HANDLE ownership strategy

Every raw `HANDLE` returned by `NtCreateFile` or `CreateFileW` is wrapped
immediately in one of two RAII owners:

- `DirHandle` owns directory handles (used for the root and every walked
  component); it is `Send + Sync` and closes exactly once in `Drop`.
- `OwnedHandle` owns one file handle; `Drop` closes exactly once, and
  ownership is only released through `into_raw` when a `std::fs::File` takes
  over (or into a `DirHandle`).

Every function that acquires a handle now does so before any fallible
operation (`tag_of`, `standard_of`, `id_of`, the `NtSetInformationFile`
calls), so an early return after acquisition releases the handle via `Drop`
instead of leaking it. There is no remaining path that calls `CloseHandle` on
a raw handle outside a `Drop` impl, and no handle is used after close
(ownership transfer is explicit and the transferor is `mem::forget`-ed).
`remove_verified` keeps the handle open for the whole hash+delete sequence so
the delete targets the exact verified object. The native NT handle-relative
design is preserved; no path-based Win32 API was introduced.

## 8e. MSI workspace threat assumptions

The MSI `msiexec` administrative extraction cannot be handle-anchored (it is
an external process) and enforces the 260-character `MAX_PATH` limit, so the
workspace lives under the user temp directory. It is **not** treated as
trusted:

- creation uses `tempfile` (exclusive, random name); a pre-existing entry is
  never reused;
- the temp directory is anchored with a [`SecureRoot`] handle held for the
  workspace lifetime, and cleanup is handle-anchored: a reparse child is
  unlinked (or refused), never traversed, so cleanup cannot delete an
  unexpected directory;
- the extracted tree is imported through its own [`SecureRoot`] anchor
  (no-follow listing, handle-relative opens and reads); a reparse point
  anywhere in the tree is refused and nothing is written through one;
- every write into the install root is created relative to a pinned
  destination parent handle, so a concurrent `%TEMP%` writer can make the
  import fail closed but cannot redirect it into the install root.

Residual assumption: another process running as the same user can write under
`%TEMP%`. Such a process can substitute entries or make the import fail; it
cannot escape the destination tree or make cleanup delete outside the
workspace. A `%TEMP%` path longer than roughly 55 characters can still exceed
`MAX_PATH`; the failure message includes the `Error 1304` line with the
offending path.

## 9. Evidence and raw test results

Environment and exact commands are recorded below. Linux results are from a
native WSL2 Ubuntu run with rustc/cargo 1.100.1. Windows results come from the
repository's GitHub Actions `windows-latest` jobs (a real Windows host, where
junctions can be created without elevation); this audit machine has no MSVC
linker, so it cannot run Windows tests natively, and that limitation is stated
rather than papered over.

### Linux (native)

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | PASS |
| `cargo check --locked --all-targets --all-features` | PASS |
| `cargo clippy --locked --all-targets --all-features -- -D warnings` | PASS (no warnings) |
| `cargo test --locked --all-features --no-fail-fast` | PASS — all test targets and 23 doc-tests; see the `test result: ok` lines in the validation log summary below |
| `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --document-private-items` | PASS |
| `cargo test --locked --all-features --test transaction_tests` | PASS — 45 passed, 0 failed |
| `cargo test --locked --all-features --test installer_safety_tests` | PASS — 24 passed, 0 failed |
| `cargo test --locked --all-features --test plan_tests` | PASS — 11 passed, 0 failed |

Per-target summary from the full run (all `test result: ok`):

```
All 33 test targets passed with 0 failures: the library unit tests report 294
passed (up from 276 — the 18 new secure-filesystem and maintenance unit tests
are included), and every integration target is green. Two tests in one target
(`manifest_preview_cache_dir_tests`) and four in `e2e_tests` are pre-existing
`#[ignore]` entries. All 23 doc-tests passed. Representative per-target
results:

```
transaction_tests:        45 passed, 0 failed
installer_safety_tests:   24 passed, 0 failed
maintenance_tests:        12 passed, 0 failed
plan_tests:               11 passed, 0 failed
unit_tests:                5 passed, 0 failed
integration_test:          5 passed, 0 failed
lib (unittests):         294 passed, 0 failed
```
```

### Windows

Local Windows execution was not possible on the audit machine (no MSVC
linker/Windows SDK; see the report to the user). The Windows backend was
type-checked from Linux with
`cargo check --lib --target x86_64-pc-windows-msvc --no-default-features --features native-tls`
(PASS), and the real Windows behavior — junctions, `NtCreateFile` handle
walks, junction deletion, file-symlink skips — is exercised by the GitHub
Actions `windows-latest` jobs listed in PR #219. A skipped Windows test is
reported explicitly by the test (`SKIP: ...`) and is not counted as coverage.

### Baseline comparison

- `cargo test ... --test plan_tests` was run against a clean `git archive HEAD`
  checkout: `apply_no_cache_uses_temporary_payload_cache` passes there. The
  first implementation rev introduced a regression by not creating a missing
  install root before `Transaction::begin`; `begin` now creates the root on
  first use (matching the historical lock-file behavior) and the test passes.
- `tests/cache_gc_cli_tests.rs` was not rustfmt-clean at `HEAD` under the local
  rustfmt; the formatting-only normalization in the test commit restores
  `cargo fmt --check` green. No behavioral change.
- The GitHub Actions `Test Action` SDK matrix failure for SDK 28000 was
  reproduced and attributed to the transaction staging path, not to the SDK
  payload: `msiexec /a` writes through `MAX_PATH` (260), and the staging
  prefix (`.msvc-kit/transactions/<id>/packages/<pkg>`) pushed the SDK's
  ~200-character `Windows Kits\10\References\...` paths past the limit. The
  same MSI payload extracts successfully into an 11-character `TARGETDIR` and
  fails with 1603 / `Error 1304` into a 98-character transaction-shaped
  `TARGETDIR`. Fixed by extracting MSI payloads into a short temp workspace
  and importing the tree through the secure root (see §8.1).

## 10. Independent review checklist

A second review pass over the new abstraction and every unsafe block:

| Review item | Finding |
|---|---|
| Intermediate-component race | Guarded: every component is opened relative to its parent handle with no-follow; an already-opened handle pins the directory object. |
| Final-component race | Guarded: `O_EXCL`/`FILE_CREATE` for create; `renameat`/`FileRenameInformation` never follow the final component for rename; `unlinkat`/disposition delete the entry/object. |
| Handle lifetime | `DirHandle` owns its handle and closes it exactly once (Drop); child handles are independent of parents after open. No handle is used after close. |
| Handle/path confusion | All secure APIs take root-relative paths and refuse absolute/`..` components; no API re-resolves a path after opening a handle. |
| Cross-volume rename | The backup directory is under the root, so it is same-volume. A cross-volume rename fails with `EXDEV`/`STATUS_NOT_SAME_DEVICE` and is reported, never silently copy+deleted. |
| No-replace rename | Linux/Android `renameat2(RENAME_NOREPLACE)`, Apple `renamex_np(RENAME_EXCL)`, Redox `RENAME_NOREPLACE`, Windows `ReplaceIfExists=false`; other Unix targets fail closed. Never implemented as `stat`+`renameat`. Unsupported flag (`EINVAL`/`ENOSYS`/`EOPNOTSUPP`) fails closed. |
| Uninstall identity-safe deletion | Windows deletes the verified handle via `FileDispositionInformation`; Unix captures into `.msvc-kit/clean-quarantine` atomically, verifies, then unlinks only the captured object and restores a failed verification with a no-replace rename. Never `open -> hash -> close -> path-remove`. |
| Special-file rejection | Journal/lock/manifest/marker appends and opens validate the *opened object* (`fstat` on Unix; tag + directory flag + `FILE_NON_DIRECTORY_FILE` on Windows) and reject FIFOs, sockets, devices and directories; `O_NONBLOCK` prevents a FIFO from blocking the open. `symlink_metadata` is never used as the validation. |
| Windows HANDLE lifetime | Every acquired handle is wrapped in `DirHandle`/`OwnedHandle` before any fallible call; `Drop` closes exactly once. No raw `CloseHandle` outside a `Drop` impl; no use-after-close; ownership transfer is explicit `into_raw`. |
| Cleanup escaping the root | `remove_dir_all` walks levels through handles, refuses a reparse-point tree root, and unlinks (never recurses into) reparse children. |
| Rollback escaping the root | Restores use `rename_verified` (pinned parents + source identity) or read+`write_file_atomic`; deletes use `remove_file`. Journal paths are validated as normal components. |
| Recovery escaping the root | Enumerates the transaction directory through the secure root; refuses non-directory/reparse entries; cleans with secure recursive delete. |
| Windows reparse edges | Junctions, symlinks and mount points all carry a non-zero reparse tag; tag checks are performed on the opened handle, never by `GetFileAttributes`. Directory-typed reparse points are opened with `FILE_DIRECTORY_FILE` retry and still tag-checked. `FILE_FLAG_OPEN_REPARSE_POINT` is never assumed to protect intermediate components; `NtCreateFile` `RootDirectory` is used per component. |
| Unix mount points | A bind mount requires privilege (out of scope); the component walk does not follow symlinks. Cross-device components are not silently traversed because opens are relative to the parent handle (a mount point is a real directory object; it requires privileges to create). |
| Unsafe Rust soundness | Unsafe is confined to `secure_fs/windows.rs`: FFI calls with documented invariants, buffer allocations aligned for the structures they receive, `read_unaligned` for kernel-returned records, and handle ownership transferred to `std::fs::File` exactly once. Unix backend uses safe `rustix` wrappers. |
| Fallback paths | None: `unsupported.rs` fails closed; no path-based `std::fs` mutations remain in the transaction, extraction, maintenance and MSI-import flows. |
| False `Committed` state | `verify_visible` compares object identity after every create/replace; a mismatch fails the commit before the marker is written. |

## 11. Cross-platform behavior matrix

`SecureRoot` public operations and their documented Unix / Windows semantics
(the leaf operation is always applied relative to a pinned parent handle, with
no-follow on every component and reparse points refused):

| Operation | Unix | Windows |
|---|---|---|
| Create file | `openat(O_CREAT\|O_EXCL\|O_NOFOLLOW)` | `NtCreateFile(FILE_CREATE)` (collision = error) |
| Create directory | `mkdirat` + `openat(O_DIRECTORY\|O_NOFOLLOW)` | `NtCreateFile(FILE_CREATE, FILE_DIRECTORY_FILE)` |
| Replace file | `openat(O_CREAT\|O_TRUNC\|O_NOFOLLOW)` then fstat-validate | `NtCreateFile(FILE_OPEN)` + truncate the opened handle (reparse refused) |
| Rename with replacement | `renameat` | `NtSetInformationFile(FileRenameInformation, ReplaceIfExists=true)` |
| Rename without replacement | `renameat2(RENAME_NOREPLACE)` / `renamex_np(RENAME_EXCL)` / `RENAME_NOREPLACE`; other Unix fails closed | `NtSetInformationFile(..., ReplaceIfExists=false)` |
| Read file | `openat(O_RDONLY\|O_NOFOLLOW)` + fstat regular check | `NtCreateFile(FILE_OPEN)` + tag/directory check |
| Append file | `openat(O_WRONLY\|O_APPEND\|O_NOFOLLOW)` + fstat regular check | `NtCreateFile(FILE_OPEN_IF, FILE_APPEND_DATA)` + tag/directory check |
| Delete file / reparse | `unlinkat` | `NtSetInformationFile(FileDispositionInformation)` on the opened object |
| Delete verified (identity-safe) | capture to `.msvc-kit/clean-quarantine` + verify + unlink + restore-on-fail | open with DELETE + verify through handle + disposition delete |
| Delete empty directory | `unlinkat(AT_REMOVEDIR)` | disposition delete on the directory handle |
| Enumerate directory | `Dir::read_from` + `statat(AT_SYMLINK_NOFOLLOW)` per entry | `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` |
| Read file identity | `statat(AT_SYMLINK_NOFOLLOW)` (device+inode) | `GetFileInformationByHandleEx(FileIdInfo)` (volume serial + file id) |
| Verify identity before deletion | captured identity compared before unlink | id compared through the open handle before disposition delete |

Behavioral equivalence notes:

- File identity is `(st_dev, st_ino)` on Unix and `(VolumeSerialNumber,
  FileId)` on Windows; both are captured through an open handle, so a path
  substitution cannot change what was verified.
- Delete-verified is the one operation with a platform-specific shape
  (Windows has delete-by-handle; Unix captures-then-unlinks). Both delete the
  exact object whose contents were hashed; neither deletes a name resolution
  performed after hashing.
- No-replace rename is atomic on Linux/Android/Apple/Redox/Windows and fails
  closed on every other Unix target.
- There is no silent fallback to a path-based filesystem API on any platform:
  `unsupported.rs` returns an explicit error for every operation.

## 12. Known limitations and explicitly unsupported cases

| Case | Status |
|---|---|
| MSI `msiexec` administrative extraction (external process) | Partially mitigated (§8e): writes to a short temp workspace that is not treated as trusted; import is handle-anchored; cleanup is handle-anchored. The msiexec write itself is by path and cannot be intercepted. |
| `%TEMP%` same-user concurrent writer | Residual race: can substitute entries or make the import fail; cannot redirect into the install root or make cleanup delete outside the workspace. |
| Unix target without `RENAME_NOREPLACE`/`RENAME_EXCL` | Unsupported / fail-closed: identity-checked deletion and no-replace rename refuse rather than fall back to `renameat`. |
| File-content substitution inside the root | Not prevented; detected by hashes and reported (ownership/clean/verify). |
| Privileged attackers (root/Administrator, mount privileges, kernel/filesystem compromise) | Out of scope. |
| Ancestors of the configured install root | Trust anchor chosen by the caller; validated at `SecureRoot::open`. |
| `src/install_into_vs` (copies into a VS installation by path) | Non-mutating w.r.t. the transaction boundary; outside the audit scope. |

## 13. Implementation / tested status

| Area | Status |
|---|---|
| Unix no-replace rename | Implemented and tested (Linux native; Apple/Redox compiled by the cfg, not run here). |
| Manifest-driven cleanup | Implemented and tested (Linux native; Windows identity-delete exercised by CI `windows-latest`). |
| Journal/lock special-file rejection | Implemented and tested (Linux native; Windows covered by the regular-file/tag validation and CI). |
| Windows HANDLE ownership | Implemented; RAII-audited by inspection + lifetime tests (Windows-only, run on CI `windows-latest`). |
| MSI workspace | Implemented; threat assumptions documented (§8e); Windows-only tests run on CI. |
| Cross-platform matrix | Documented (§11); equivalence holds on both backends with the delete-verified shape difference noted. |
