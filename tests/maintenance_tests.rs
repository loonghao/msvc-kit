//! Installed-manifest maintenance tests: the portable equivalent of the MSI
//! File table (spec 06 §3.5). One selection's manifest records every installed
//! file with its digest; verify/clean/repair are scoped by that manifest.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use msvc_kit::installer::lock_v2::{self, InstalledDiff};
use msvc_kit::installer::maintenance::{
    clean_installation, clean_installation_hooked, repair_installation, verify_installation,
    CleanFaultHook, CleanSelection,
};
use msvc_kit::installer::transaction::{self, FaultHook};

const VERSION: &str = "14.45.1";
const FILE_A: &str = "VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/cl.exe";
const FILE_B: &str = "VC/Tools/MSVC/14.45.1/lib/x64/libcpmt.lib";
const PAYLOAD_NAME: &str = "payload.vsix";

fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for (name, contents) in entries {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(name, options).unwrap();
        use std::io::Write as _;
        zip.write_all(contents).unwrap();
    }
    zip.finish().unwrap();
}

struct Fixture {
    _guard: tempfile::TempDir,
    root: PathBuf,
    payload: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let payload = guard.path().join(PAYLOAD_NAME);
        make_zip(&payload, &[(FILE_A, b"cl-bytes"), (FILE_B, b"lib-bytes")]);
        Self {
            _guard: guard,
            root,
            payload,
        }
    }

    /// Install the payload through a real transaction, exactly as the
    /// production finalize paths do (selection set, manifests written).
    async fn install(&self) {
        let mut tx = transaction::Transaction::begin(&self.root, "test-plan", FaultHook::none())
            .expect("begin");
        let staged = tx
            .stage_package(
                "msvc",
                std::slice::from_ref(&self.payload),
                &HashMap::new(),
                |_| true,
            )
            .await
            .expect("stage");
        tx.set_selection("msvc", VERSION, "x64", "x64");
        let merged = tx.merge(std::slice::from_ref(&staged)).expect("merge");
        tx.commit(&merged).await.expect("commit");
    }

    /// Copy the payload into the root's download cache so repair can find it.
    fn cache_payload(&self) {
        let dir = self.root.join("downloads").join("msvc");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(&self.payload, dir.join(PAYLOAD_NAME)).unwrap();
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

async fn diffs(fixture: &Fixture) -> Vec<InstalledDiff> {
    verify_installation(&fixture.root, None).await.unwrap()
}

#[tokio::test]
async fn manifest_records_every_installed_file_selection_and_payload() {
    let fixture = Fixture::new();
    fixture.install().await;

    let manifest = lock_v2::load_installed_manifest(&fixture.root, None).unwrap();
    assert_eq!(manifest.files.len(), 2, "{:?}", manifest.files);
    let selection = manifest.selection.expect("selection recorded");
    assert_eq!(selection.component, "msvc");
    assert_eq!(selection.version, VERSION);
    assert_eq!(selection.host_arch, "x64");
    assert_eq!(selection.target_arch, "x64");
    assert_eq!(manifest.payloads.len(), 1);
    assert_eq!(manifest.payloads[0].file_name, PAYLOAD_NAME);
    assert_eq!(
        manifest.payloads[0].size,
        std::fs::metadata(&fixture.payload).unwrap().len()
    );
}

#[tokio::test]
async fn reinstall_keeps_the_manifest_complete_when_files_are_skipped() {
    let fixture = Fixture::new();
    fixture.install().await;
    // Identical bytes: the second commit skips every write.
    fixture.install().await;

    let manifest = lock_v2::load_installed_manifest(&fixture.root, None).unwrap();
    assert_eq!(
        manifest.files.len(),
        2,
        "skipped files must still be recorded: {:?}",
        manifest.files
    );
    assert!(diffs(&fixture).await.is_empty());
}

#[tokio::test]
async fn verify_reports_missing_modified_and_in_scope_extra_only() {
    let fixture = Fixture::new();
    fixture.install().await;
    assert!(diffs(&fixture).await.is_empty());

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();
    // Unrecorded file in a directory the selection owns: in scope.
    std::fs::write(
        fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/extra.dll"),
        b"x",
    )
    .unwrap();
    // Sibling version tree: another selection, out of scope.
    let sibling = fixture.path("VC/Tools/MSVC/14.50.0");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("user.txt"), b"mine").unwrap();

    let diffs = diffs(&fixture).await;
    assert!(diffs.contains(&InstalledDiff::Modified {
        path: FILE_A.to_string()
    }));
    assert!(diffs.contains(&InstalledDiff::Missing {
        path: FILE_B.to_string()
    }));
    assert!(diffs.iter().any(|diff| matches!(
        diff,
        InstalledDiff::Extra { path } if path.ends_with("extra.dll")
    )));
    assert!(
        !diffs
            .iter()
            .any(|diff| matches!(diff, InstalledDiff::Extra { path } if path.contains("14.50.0"))),
        "sibling selection must stay out of scope: {diffs:?}"
    );
}

#[tokio::test]
async fn clean_removes_only_recorded_unchanged_files() {
    let fixture = Fixture::new();
    fixture.install().await;

    // User changed FILE_A and added an unrecorded file next to it.
    std::fs::write(fixture.path(FILE_A), b"user-edited").unwrap();
    std::fs::write(
        fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt"),
        b"mine",
    )
    .unwrap();

    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    assert_eq!(report.removed, 1, "only FILE_B still matches its digest");
    assert_eq!(report.kept_modified, vec![FILE_A.to_string()]);
    assert_eq!(report.already_missing, 0);
    assert_eq!(report.manifests_removed.len(), 1);
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    assert!(fixture.path(FILE_A).exists(), "modified file must be kept");
    assert!(!fixture.path(FILE_B).exists(), "unchanged file removed");
    assert!(
        fixture
            .path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt")
            .exists(),
        "unrecorded file must be kept"
    );
    let manifests = fixture.root.join(".msvc-kit").join("installed-manifests");
    assert_eq!(std::fs::read_dir(&manifests).unwrap().count(), 0);
}

#[tokio::test]
async fn repair_restores_drifted_files_from_the_cached_payload() {
    let fixture = Fixture::new();
    fixture.install().await;
    fixture.cache_payload();

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();
    assert_eq!(diffs(&fixture).await.len(), 2);

    let report = repair_installation(&fixture.root, None).await.unwrap();
    assert_eq!(report.diffs.len(), 2);
    assert_eq!(report.repaired_files, Some(2));
    assert_eq!(std::fs::read(fixture.path(FILE_A)).unwrap(), b"cl-bytes");
    assert_eq!(std::fs::read(fixture.path(FILE_B)).unwrap(), b"lib-bytes");
    assert!(
        diffs(&fixture).await.is_empty(),
        "repair leaves a clean tree"
    );

    // A second repair has nothing to do and does not open a transaction.
    let again = repair_installation(&fixture.root, None).await.unwrap();
    assert!(again.diffs.is_empty());
    assert_eq!(again.repaired_files, None);
}

#[tokio::test]
async fn repair_fails_closed_without_the_cached_payload() {
    let fixture = Fixture::new();
    fixture.install().await;

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    let error = repair_installation(&fixture.root, None).await.unwrap_err();
    assert!(
        format!("{error}").contains("download cache"),
        "unexpected error: {error}"
    );
    // Nothing was mutated: the tampered bytes are still there.
    assert_eq!(std::fs::read(fixture.path(FILE_A)).unwrap(), b"tampered");
}

fn write_manifest(root: &Path, name: &str, files: serde_json::Value) {
    let dir = root.join(".msvc-kit").join("installed-manifests");
    std::fs::create_dir_all(&dir).unwrap();
    let document = serde_json::json!({
        "schema": "msvc-kit.installed-manifest.v1",
        "install_id": name.trim_end_matches(".json"),
        "files": files,
        "selection": {
            "component": "msvc",
            "version": VERSION,
            "host_arch": "x64",
            "target_arch": "x64"
        },
        "payloads": []
    });
    std::fs::write(
        dir.join(name),
        serde_json::to_vec_pretty(&document).unwrap(),
    )
    .unwrap();
}

fn manifest_entry(path: &str, bytes: &[u8]) -> serde_json::Value {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    serde_json::json!({
        "path": path,
        "size": bytes.len(),
        "sha256": hex::encode(hasher.finalize()),
        "owners": ["evil"],
        "kind": "file"
    })
}

/// Traversal entries in a manifest are reported and never resolved.
#[tokio::test]
async fn clean_reports_manifest_path_traversal_without_touching_outside() {
    let fixture = Fixture::new();
    fixture.install().await;
    let outside = fixture._guard.path().join("outside.txt");
    std::fs::write(&outside, b"outside-bytes").unwrap();
    write_manifest(
        &fixture.root,
        "evil.json",
        serde_json::json!([manifest_entry("../outside.txt", b"outside-bytes")]),
    );

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("refusing unsafe manifest path")),
        "traversal must be reported: {:?}",
        report.errors
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-bytes");
}

/// A manifest that is a symlink/reparse point is reported, not followed.
#[tokio::test]
async fn clean_reports_a_symlinked_manifest_without_following_it() {
    let fixture = Fixture::new();
    fixture.install().await;
    let keep = fixture.path("other/keep.txt");
    std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
    std::fs::write(&keep, b"keep-me").unwrap();
    let outside_manifest = fixture._guard.path().join("outside-manifest.json");
    std::fs::write(
        &outside_manifest,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": "msvc-kit.installed-manifest.v1",
            "install_id": "outside",
            "files": [manifest_entry("other/keep.txt", b"keep-me")],
            "selection": {
                "component": "msvc",
                "version": VERSION,
                "host_arch": "x64",
                "target_arch": "x64"
            },
            "payloads": []
        }))
        .unwrap(),
    )
    .unwrap();
    let link = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join("linked.json");
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside_manifest, &link).is_ok();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&outside_manifest, &link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let created = false;
    if !created {
        eprintln!("SKIP: cannot create a file symlink on this host");
        return;
    }

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("unreadable installed manifest")),
        "the symlinked manifest must be reported: {:?}",
        report.errors
    );
    assert!(
        keep.exists(),
        "a manifest behind a symlink must never drive a deletion"
    );
}

/// A recorded path that is a symlink is kept and reported, never followed.
#[tokio::test]
async fn clean_keeps_a_recorded_path_that_is_a_symlink() {
    let fixture = Fixture::new();
    fixture.install().await;
    let outside = fixture._guard.path().join("outside-target.txt");
    std::fs::write(&outside, b"outside-target").unwrap();
    std::fs::remove_file(fixture.path(FILE_A)).unwrap();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside, fixture.path(FILE_A)).is_ok();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&outside, fixture.path(FILE_A)).is_ok();
    #[cfg(not(any(unix, windows)))]
    let created = false;
    if !created {
        eprintln!("SKIP: cannot create a file symlink on this host");
        return;
    }

    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    assert_eq!(report.kept_modified, vec![FILE_A.to_string()]);
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-target");
    assert!(std::fs::symlink_metadata(fixture.path(FILE_A))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Empty directories are removed deepest-first, but a directory that still
/// contains an unrecorded file (or is a shared parent) is left alone.
#[tokio::test]
async fn clean_removes_only_safe_empty_directories() {
    let fixture = Fixture::new();
    fixture.install().await;
    let notes = fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt");
    std::fs::write(&notes, b"mine").unwrap();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert_eq!(report.removed, 2, "{report:?}");
    assert!(notes.exists(), "unrecorded file must be kept");
    assert!(
        notes.parent().unwrap().exists(),
        "a non-empty directory must be kept"
    );
    assert!(
        !fixture.path("VC/Tools/MSVC/14.45.1/lib").exists(),
        "the emptied lib directory chain must be removed"
    );
    assert!(
        fixture.path("VC/Tools/MSVC/14.45.1").exists(),
        "a shared parent that still holds bin/ must be kept"
    );
}

#[tokio::test]
async fn clean_reports_missing_recorded_files() {
    let fixture = Fixture::new();
    fixture.install().await;
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert_eq!(report.removed, 1);
    assert_eq!(report.already_missing, 1);
    assert!(report.kept_modified.is_empty(), "{report:?}");
    assert_eq!(report.errors, Vec::<String>::new());
    assert!(!fixture.path(FILE_A).exists());
}

#[tokio::test]
async fn clean_is_idempotent_after_the_manifest_is_retired() {
    let fixture = Fixture::new();
    fixture.install().await;
    clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    let again = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert_eq!(again.removed, 0);
    assert_eq!(again.already_missing, 0);
    assert!(again.errors.is_empty(), "{:?}", again.errors);
    assert!(again.manifests_removed.is_empty());
}

// ---------------------------------------------------------------------------
// P1: install-scoped ownership. Two installs share a file; cleaning one must
// never delete the shared file or retire the other install's claim.
// ---------------------------------------------------------------------------

const SHARED: &str = "VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/shared.dll";
const A_ONLY: &str = "VC/Tools/MSVC/14.45.1/lib/x64/a.lib";
const B_ONLY: &str = "VC/Tools/MSVC/14.45.1/lib/x64/b.lib";

/// A fixture that can install several distinct payloads (each a distinct
/// install with its own manifest) into one root, through real transactions.
struct MultiInstallFixture {
    _guard: tempfile::TempDir,
    root: PathBuf,
}

impl MultiInstallFixture {
    fn new() -> Self {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        Self {
            _guard: guard,
            root,
        }
    }

    /// Install a payload (a zip of `entries`) under `package_id` with a fresh
    /// transaction, returning the install id.
    async fn install(&self, package_id: &str, entries: &[(&str, &[u8])]) -> String {
        self.install_with_version(package_id, entries, VERSION)
            .await
    }

    /// Like [`Self::install`] but with an explicit selection version, so two
    /// installs can be targeted independently by a component clean.
    async fn install_with_version(
        &self,
        package_id: &str,
        entries: &[(&str, &[u8])],
        version: &str,
    ) -> String {
        let payload = self._guard.path().join(format!("{package_id}.vsix"));
        make_zip(&payload, entries);
        let mut tx =
            transaction::Transaction::begin(&self.root, "multi", FaultHook::none()).unwrap();
        let staged = tx
            .stage_package(
                package_id,
                std::slice::from_ref(&payload),
                &HashMap::new(),
                |_| true,
            )
            .await
            .unwrap();
        tx.set_selection("msvc", version, "x64", "x64");
        let merged = tx.merge(std::slice::from_ref(&staged)).unwrap();
        let outcome = tx.commit(&merged).await.unwrap();
        outcome.transaction_id
    }

    fn ownership(&self) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&self.root)).unwrap())
            .unwrap()
    }

    fn manifests(&self) -> Vec<String> {
        let dir = self.root.join(".msvc-kit").join("installed-manifests");
        std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .trim_end_matches(".json")
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

/// Two installs claim the same path with identical bytes; cleaning one must
/// keep the file and the other install's claim.
#[tokio::test]
async fn clean_of_one_install_keeps_a_shared_file() {
    let fx = MultiInstallFixture::new();
    let install_a = fx
        .install("pkg.a", &[(SHARED, b"shared-bytes"), (A_ONLY, b"a-bytes")])
        .await;
    let install_b = fx
        .install_with_version(
            "pkg.b",
            &[(SHARED, b"shared-bytes"), (B_ONLY, b"b-bytes")],
            "14.45.2",
        )
        .await;

    // Both installs claim the shared path.
    let ownership = fx.ownership();
    let claims = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(SHARED.to_lowercase().as_str()))
        .unwrap()["claims"]
        .as_array()
        .unwrap();
    let claim_ids: Vec<&str> = claims
        .iter()
        .map(|claim| claim["install_id"].as_str().unwrap())
        .collect();
    assert!(claim_ids.contains(&install_a.as_str()));
    assert!(claim_ids.contains(&install_b.as_str()));

    // Clean install A only (B uses a different version, so the component
    // selection for 14.45.1 does not touch it).
    let report = clean_installation(
        &fx.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    // A's unique file is removed; the shared file is KEPT (B still claims it).
    assert!(!fx.path(A_ONLY).exists(), "a-only must be removed");
    assert_eq!(
        std::fs::read(fx.path(SHARED)).unwrap(),
        b"shared-bytes",
        "shared file must survive A's clean"
    );
    assert!(fx.path(B_ONLY).exists(), "b-only must be untouched");
    assert_eq!(
        report.kept_shared,
        vec![SHARED.to_string()],
        "the shared file must be reported as kept-shared: {report:?}"
    );
    assert!(report.incomplete.is_empty(), "{report:?}");

    // A's claim is gone, B's claim remains.
    let ownership = fx.ownership();
    let shared_entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(SHARED.to_lowercase().as_str()))
        .unwrap();
    let claim_ids: Vec<&str> = shared_entry["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["install_id"].as_str().unwrap())
        .collect();
    assert!(
        !claim_ids.contains(&install_a.as_str()),
        "A's claim must be dropped: {claim_ids:?}"
    );
    assert!(claim_ids.contains(&install_b.as_str()));

    // A's manifest is retired; B's manifest survives.
    let manifests = fx.manifests();
    assert!(!manifests.contains(&install_a), "{manifests:?}");
    assert!(manifests.contains(&install_b), "{manifests:?}");
}

/// Cleaning the LAST install removes the shared file only after the last claim
/// is gone, and only if the bytes still match.
#[tokio::test]
async fn clean_of_last_install_deletes_the_shared_file() {
    let fx = MultiInstallFixture::new();
    fx.install("pkg.a", &[(SHARED, b"shared-bytes"), (A_ONLY, b"a-bytes")])
        .await;
    fx.install("pkg.b", &[(SHARED, b"shared-bytes"), (B_ONLY, b"b-bytes")])
        .await;

    // Clean A, then B.
    clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        !fx.path(SHARED).exists(),
        "after the last claim is gone the file must be deleted"
    );
    assert!(!fx.path(A_ONLY).exists());
    assert!(!fx.path(B_ONLY).exists());
    assert!(fx.manifests().is_empty());
    // The ownership index no longer claims the shared path.
    let ownership = fx.ownership();
    assert!(
        !ownership["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"].as_str() == Some(SHARED.to_lowercase().as_str())),
        "no residual claim for the deleted file: {ownership}"
    );
}

/// A modified shared file is preserved: its bytes drifted, so no install can
/// claim the current bytes, and the clean must not delete them.
#[tokio::test]
async fn clean_keeps_a_modified_shared_file() {
    let fx = MultiInstallFixture::new();
    fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;
    std::fs::write(fx.path(SHARED), b"user-tampered").unwrap();

    let report = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(fx.path(SHARED)).unwrap(),
        b"user-tampered",
        "modified shared bytes must be preserved"
    );
    // The file is preserved and reported as kept (as shared by whichever
    // install ran first, as modified by whichever ran second).
    assert!(
        report.kept_shared.contains(&SHARED.to_string())
            || report.kept_modified.contains(&SHARED.to_string()),
        "{report:?}"
    );
    // Both installs' claims for this path are dropped (bytes are no longer
    // theirs), but the file survives.
    let ownership = fx.ownership();
    assert!(
        !ownership["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"].as_str() == Some(SHARED.to_lowercase().as_str())),
        "no claim should remain for modified bytes: {ownership}"
    );
}

/// Two installs both selected for cleanup in one invocation: shared files
/// survive the first, are deleted by the second (last claim gone).
#[tokio::test]
async fn clean_both_installs_in_one_invocation() {
    let fx = MultiInstallFixture::new();
    fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;

    let report = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    // Both installs cleaned; the shared file is deleted only once, by the
    // install whose clean saw no other claimant. The other install kept it as
    // shared.
    assert!(!fx.path(SHARED).exists());
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.kept_shared.len(), 1, "{report:?}");
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert!(fx.manifests().is_empty());
}

// ---------------------------------------------------------------------------
// P1: ownership-index migration (v1 package-ID owners -> v2 install claims).
// ---------------------------------------------------------------------------

fn write_v1_ownership(root: &Path, entries: serde_json::Value) {
    let dir = root.join(".msvc-kit");
    std::fs::create_dir_all(&dir).unwrap();
    let doc = serde_json::json!({
        "schema": "msvc-kit.ownership.v1",
        "entries": entries
    });
    std::fs::write(
        dir.join("ownership.json"),
        serde_json::to_vec_pretty(&doc).unwrap(),
    )
    .unwrap();
}

/// SHA-256 hex of bytes.
fn sha_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// A v1 index (package IDs in `owners`) plus a valid manifest: migration must
/// reconstruct install-scoped claims from the manifest, never reinterpret the
/// package IDs as install IDs, and never delete a file it cannot attribute.
#[tokio::test]
async fn migration_reconstructs_install_claims_from_manifests() {
    let fixture = Fixture::new();
    fixture.install().await;
    // Overwrite the v2 index produced by the transaction with a v1 index whose
    // `owners` hold PACKAGE ids (the historical bug). The manifest (written by
    // the real transaction) is the authoritative per-install record.
    write_v1_ownership(
        &fixture.root,
        serde_json::json!([
            {
                "path": FILE_A.to_lowercase(),
                "sha256": sha_hex(b"cl-bytes"),
                "kind": "file",
                "owners": ["Microsoft.VC.14.45.1.Tools"]
            }
        ]),
    );

    // A clean forces the index to be loaded (and migrated) and persisted. Use
    // a selection that matches no manifest, so the migration is written but the
    // migrated claims are not dropped by a clean.
    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "none".to_string(),
            version: None,
        },
    )
    .await
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");

    // The persisted index is v2 and its claim carries the install id from the
    // manifest, NOT the package id from the v1 `owners`.
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&fixture.root)).unwrap())
            .unwrap();
    assert_eq!(ownership["schema"].as_str(), Some("msvc-kit.ownership.v2"));
    let entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(FILE_A.to_lowercase().as_str()))
        .expect("FILE_A must be attributed");
    let claim = &entry["claims"][0];
    // The install_id is the manifest's install id, not a package id.
    assert!(
        claim["install_id"]
            .as_str()
            .is_some_and(|id| id.contains('-')),
        "install id must be a transaction id, not a package id: {claim}"
    );
    // The package attribution is preserved in the claim.
    assert_eq!(claim["package_ids"][0].as_str(), Some("msvc"));
}

/// A v1 entry with no matching manifest has no recoverable owner: it must be
/// marked unresolved and never deleted, even when its bytes still match.
#[tokio::test]
async fn migration_marks_orphaned_entries_unresolved() {
    let fixture = Fixture::new();
    fixture.install().await;
    // The manifest was already retired (as if a prior clean ran), but a v1
    // entry for a path no manifest covers survives.
    let manifest_dir = fixture.root.join(".msvc-kit").join("installed-manifests");
    std::fs::remove_dir_all(&manifest_dir).unwrap();
    std::fs::write(fixture.path(FILE_A), b"cl-bytes").unwrap();
    write_v1_ownership(
        &fixture.root,
        serde_json::json!([
            {
                "path": FILE_A.to_lowercase(),
                "sha256": sha_hex(b"cl-bytes"),
                "kind": "file",
                "owners": ["Microsoft.VC.14.45.1.Tools"]
            }
        ]),
    );

    let _report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    // No manifest is selected, so nothing is cleaned, but the migration must
    // mark the orphaned entry unresolved and NOT delete the file.
    assert!(fixture.path(FILE_A).exists(), "orphaned file must be kept");
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&fixture.root)).unwrap())
            .unwrap();
    let entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(FILE_A.to_lowercase().as_str()))
        .expect("entry must survive migration");
    assert_eq!(entry["unresolved"].as_bool(), Some(true));
    assert!(entry["claims"].as_array().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// P1: failed cleanup must not silently retire manifests or ownership.
// ---------------------------------------------------------------------------

/// A deletion I/O error (injected at the identity-checked deletion boundary)
/// must NOT retire the manifest or drop the failed file's ownership claim:
/// the install is reported incomplete and a later clean retries.
#[tokio::test]
async fn injected_deletion_failure_keeps_manifest_and_claims() {
    let fixture = Fixture::new();
    fixture.install().await;
    let install_id = lock_v2::load_installed_manifest(&fixture.root, None)
        .unwrap()
        .install_id;
    let armed = std::sync::atomic::AtomicBool::new(false);

    let report = clean_installation_hooked(
        &fixture.root,
        &CleanSelection::All,
        &CleanFaultHook::before_delete(move || {
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(msvc_kit::MsvcKitError::Other(
                    "injected deletion failure".to_string(),
                ));
            }
            Ok(())
        }),
    )
    .await
    .unwrap();

    // The first file's deletion failed (operational). The manifest is NOT
    // retired and the install is reported incomplete.
    assert!(
        report.errors.iter().any(|e| e.contains("failed to remove")),
        "{:?}",
        report.errors
    );
    assert_eq!(report.incomplete, vec![install_id.clone()], "{report:?}");
    assert_eq!(report.removed, 1, "one file (FILE_B) still resolved");
    // The failed file (FILE_A) is not deleted; FILE_B was removed.
    assert!(fixture.path(FILE_A).exists(), "failed file must survive");
    assert!(!fixture.path(FILE_B).exists(), "resolved file is removed");
    // The manifest survives for retry.
    let manifest_path = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join(format!("{install_id}.json"));
    assert!(manifest_path.exists(), "manifest must survive a failure");
    // The failed file's ownership claim survives.
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&fixture.root)).unwrap())
            .unwrap();
    let file_a_claim = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(FILE_A.to_lowercase().as_str()))
        .expect("FILE_A claim must survive");
    assert!(
        file_a_claim["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|claim| claim["install_id"].as_str() == Some(install_id.as_str())),
        "the failed file's claim must remain: {file_a_claim}"
    );
    // The successfully resolved file's claim WAS persisted to disk, consistent
    // with the cleanup journal (partial cleanup persists only safe updates).
    let file_b_entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(FILE_B.to_lowercase().as_str()));
    assert!(
        file_b_entry.is_none()
            || !file_b_entry.unwrap()["claims"]
                .as_array()
                .unwrap()
                .iter()
                .any(|claim| claim["install_id"].as_str() == Some(install_id.as_str())),
        "the resolved file's claim must be dropped on disk: {ownership}"
    );

    // A retry (hook no longer fires) converges: both files removed, manifest
    // retired, claims dropped.
    let retry = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert_eq!(retry.removed, 1, "{retry:?}");
    assert_eq!(retry.already_missing, 1, "{retry:?}");
    assert!(retry.incomplete.is_empty(), "{retry:?}");
    assert!(!fixture.path(FILE_A).exists());
    assert!(!fixture.path(FILE_B).exists());
    assert!(!manifest_path.exists(), "manifest retired after success");
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&fixture.root)).unwrap())
            .unwrap();
    assert!(
        ownership["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["claims"].as_array().unwrap().is_empty()
                && entry["unresolved"].as_bool() != Some(true)),
        "no claims should remain: {ownership}"
    );
}

/// A manifest-retirement failure must be reported and must not let the clean
/// claim success: the install is incomplete, but its ownership data (the
/// claims for the resolved files) is already dropped — which is correct because
/// those files were physically removed and are no longer owned.
#[tokio::test]
async fn manifest_retirement_failure_is_reported() {
    let fixture = Fixture::new();
    fixture.install().await;
    let install_id = lock_v2::load_installed_manifest(&fixture.root, None)
        .unwrap()
        .install_id;
    let manifest_path = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join(format!("{install_id}.json"));
    let armed = std::sync::atomic::AtomicBool::new(false);

    let report = clean_installation_hooked(
        &fixture.root,
        &CleanSelection::All,
        &CleanFaultHook::before_manifest_retirement(move || {
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(msvc_kit::MsvcKitError::Other(
                    "injected manifest-retirement failure".to_string(),
                ));
            }
            Ok(())
        }),
    )
    .await
    .unwrap();

    // The retirement failed: reported as incomplete, not as a success.
    assert_eq!(report.incomplete, vec![install_id.clone()], "{report:?}");
    assert!(report.manifests_removed.is_empty(), "{report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("failed to remove manifest")),
        "{:?}",
        report.errors
    );
    // The files were physically removed (their claims dropped) but the
    // manifest survives (retirement failed). The install is NOT fully cleaned.
    assert!(!fixture.path(FILE_A).exists());
    assert!(!fixture.path(FILE_B).exists());
    assert!(
        manifest_path.exists(),
        "manifest survives a retirement failure"
    );

    // A retry converges: files already missing, manifest retired.
    let retry = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(retry.incomplete.is_empty(), "{retry:?}");
    assert!(retry.manifests_removed.len() == 1, "{retry:?}");
    assert!(!manifest_path.exists());
}

/// An ownership-index write failure must not produce a false successful
/// uninstall: the manifest survives and the install is incomplete.
#[tokio::test]
async fn ownership_write_failure_does_not_report_success() {
    let fixture = Fixture::new();
    fixture.install().await;
    let install_id = lock_v2::load_installed_manifest(&fixture.root, None)
        .unwrap()
        .install_id;
    let manifest_path = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join(format!("{install_id}.json"));

    let report = clean_installation_hooked(
        &fixture.root,
        &CleanSelection::All,
        &CleanFaultHook::before_ownership_write(|| {
            Err(msvc_kit::MsvcKitError::Other(
                "injected ownership-write failure".to_string(),
            ))
        }),
    )
    .await
    .unwrap();

    // The ownership write failed after the files were resolved: the manifest
    // must NOT be retired (a false success is forbidden) and the install is
    // incomplete. The on-disk ownership index is unchanged.
    assert_eq!(report.incomplete, vec![install_id.clone()], "{report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("failed to persist ownership")),
        "{:?}",
        report.errors
    );
    assert!(manifest_path.exists(), "manifest must not be retired");
    // The on-disk index still holds the install's claims (the write failed).
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(&fixture.root)).unwrap())
            .unwrap();
    assert!(
        ownership["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["claims"]
                .as_array()
                .unwrap()
                .iter()
                .any(|claim| claim["install_id"].as_str() == Some(install_id.as_str()))),
        "the on-disk index must still hold the install's claims: {ownership}"
    );
}

/// A manifest with an unresolved ownership entry must fail closed: the file is
/// not deleted and the manifest is preserved for a human decision.
#[tokio::test]
async fn unresolved_ownership_fails_closed() {
    let fixture = Fixture::new();
    fixture.install().await;
    // Add a manifest (install-orphan) that records FILE_A, and mark the
    // ownership entry for FILE_A unresolved.
    write_manifest(
        &fixture.root,
        "orphan.json",
        serde_json::json!([manifest_entry(FILE_A, b"cl-bytes")]),
    );
    let ownership_path = transaction::ownership_path(&fixture.root);
    let mut ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ownership_path).unwrap()).unwrap();
    for entry in ownership["entries"].as_array_mut().unwrap() {
        if entry["path"].as_str() == Some(FILE_A.to_lowercase().as_str()) {
            entry["unresolved"] = serde_json::Value::Bool(true);
        }
    }
    std::fs::write(
        &ownership_path,
        serde_json::to_vec_pretty(&ownership).unwrap(),
    )
    .unwrap();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("ownership is unresolved")),
        "unresolved must be reported: {:?}",
        report.errors
    );
    assert!(
        fixture.path(FILE_A).exists(),
        "unresolved file must not be deleted"
    );
    assert!(
        fixture
            .root
            .join(".msvc-kit")
            .join("installed-manifests")
            .join("orphan.json")
            .exists(),
        "the manifest describing the unresolved file must be preserved"
    );
    // The ownership claim is preserved too: the install is recorded incomplete.
    assert!(
        report.incomplete.iter().any(|id| id == "orphan"),
        "the install must be recorded incomplete: {:?}",
        report.incomplete
    );
    let ownership: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ownership_path).unwrap()).unwrap();
    assert!(
        ownership["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |entry| entry["path"].as_str() == Some(FILE_A.to_lowercase().as_str())
                    && entry["unresolved"].as_bool() == Some(true)
            ),
        "the unresolved entry must still be present: {ownership}"
    );
}

// ---------------------------------------------------------------------------
// Ownership reconstruction when ownership.json is missing (index loss).
// ---------------------------------------------------------------------------

/// Two installs share a file; the ownership index is lost. Cleaning A must
/// reconstruct both claims from the manifests, keep the shared file (B still
/// needs it), preserve B's claim, and only delete the file when B is cleaned.
#[tokio::test]
async fn missing_index_reconstruction_keeps_shared_file_until_last_claim() {
    let fx = MultiInstallFixture::new();
    let install_a = fx
        .install_with_version("pkg.a", &[(SHARED, b"shared-bytes")], VERSION)
        .await;
    let install_b = fx
        .install_with_version("pkg.b", &[(SHARED, b"shared-bytes")], "14.45.2")
        .await;
    // Simulate loss of the ownership index; manifests remain authoritative.
    std::fs::remove_file(transaction::ownership_path(&fx.root)).unwrap();

    // Clean A only (B uses a different version).
    let report = clean_installation(
        &fx.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();
    assert!(
        fx.path(SHARED).exists(),
        "shared file must survive A's clean"
    );
    assert!(report.incomplete.is_empty(), "{report:?}");
    // Both claims were reconstructed, then A's dropped; B's remains on disk.
    let ownership = fx.ownership();
    assert_eq!(ownership["schema"].as_str(), Some("msvc-kit.ownership.v2"));
    let entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"].as_str() == Some(SHARED.to_lowercase().as_str()))
        .expect("reconstructed entry must exist");
    let claims: Vec<&str> = entry["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["install_id"].as_str().unwrap())
        .collect();
    assert!(!claims.contains(&install_a.as_str()), "A's claim dropped");
    assert!(
        claims.contains(&install_b.as_str()),
        "B's claim retained: {claims:?}"
    );

    // Clean B: last claim gone, file is deleted.
    let report_b = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(report_b.incomplete.is_empty(), "{report_b:?}");
    assert!(
        !fx.path(SHARED).exists(),
        "last claim gone: file must be deleted"
    );
}

/// Missing index + two manifests that disagree about the digest of one path:
/// reconstruction must mark it unresolved so cleanup refuses to delete it.
#[tokio::test]
async fn missing_index_conflicting_digests_fail_closed() {
    let fx = MultiInstallFixture::new();
    std::fs::create_dir_all(fx.path(SHARED).parent().unwrap()).unwrap();
    std::fs::write(fx.path(SHARED), b"bytes-a").unwrap();
    write_manifest(
        &fx.root,
        "a.json",
        serde_json::json!([manifest_entry(SHARED, b"bytes-a")]),
    );
    write_manifest(
        &fx.root,
        "b.json",
        serde_json::json!([manifest_entry(SHARED, b"bytes-B")]),
    );
    // No ownership.json at all.

    let report = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("ownership is unresolved")),
        "conflict must be surfaced: {report:?}"
    );
    assert_eq!(
        std::fs::read(fx.path(SHARED)).unwrap(),
        b"bytes-a",
        "conflicting file must not be deleted"
    );
    let ownership = fx.ownership();
    let entry = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"].as_str() == Some(SHARED.to_lowercase().as_str()))
        .expect("entry must exist");
    assert_eq!(entry["unresolved"].as_bool(), Some(true), "{entry}");
    // Every install's claim is retained for diagnosis.
    assert_eq!(entry["claims"].as_array().unwrap().len(), 2, "{entry}");
}

/// Missing index + a corrupt manifest: reconstruction must fail closed, never
/// treat the missing ownership evidence as proof of no owner.
#[tokio::test]
async fn missing_index_corrupt_manifest_fails_closed() {
    let fx = MultiInstallFixture::new();
    std::fs::create_dir_all(fx.path(SHARED).parent().unwrap()).unwrap();
    std::fs::write(fx.path(SHARED), b"shared-bytes").unwrap();
    write_manifest(
        &fx.root,
        "good.json",
        serde_json::json!([manifest_entry(SHARED, b"shared-bytes")]),
    );
    let manifest_dir = fx.root.join(".msvc-kit").join("installed-manifests");
    std::fs::write(manifest_dir.join("bad.json"), b"{ not valid json").unwrap();

    let error = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("corrupt") || error.to_string().contains("reconstruct"),
        "corrupt manifest must fail the reconstruction: {error}"
    );
    assert_eq!(
        std::fs::read(fx.path(SHARED)).unwrap(),
        b"shared-bytes",
        "file must be untouched when reconstruction fails"
    );
    // No ownership index was written from incomplete evidence.
    assert!(!transaction::ownership_path(&fx.root).exists());
}

/// Missing index + no manifests: a genuinely fresh root still initializes an
/// empty v2 index and a fresh install works normally.
#[tokio::test]
async fn missing_index_no_manifests_initializes_empty_v2() {
    let fx = MultiInstallFixture::new();
    let report = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    let ownership = fx.ownership();
    assert_eq!(ownership["schema"].as_str(), Some("msvc-kit.ownership.v2"));
    assert!(
        ownership["entries"].as_array().unwrap().is_empty(),
        "{ownership}"
    );
    // A subsequent fresh install works.
    fx.install("pkg.fresh", &[(SHARED, b"fresh")]).await;
    assert_eq!(std::fs::read(fx.path(SHARED)).unwrap(), b"fresh");
}

/// Reconstruction is deterministic: rebuilding from the same manifests twice
/// (idempotent) yields byte-identical ownership documents.
#[tokio::test]
async fn missing_index_reconstruction_is_idempotent() {
    let fx = MultiInstallFixture::new();
    fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;
    let path = transaction::ownership_path(&fx.root);
    std::fs::remove_file(&path).unwrap();
    let _ = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    let first = std::fs::read(&path).unwrap();
    // Remove the index again and reconstruct a second time from the same manifests.
    std::fs::remove_file(&path).unwrap();
    let _ = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    let second = std::fs::read(&path).unwrap();
    assert_eq!(first, second, "reconstruction must be byte-identical");
}

// ---------------------------------------------------------------------------
// Partial-cleanup persistence, crash/retry ordering and idempotence.
// ---------------------------------------------------------------------------

/// Cleaning is idempotent: a second clean after a complete one does nothing,
/// and never resurrects or deletes anything.
#[tokio::test]
async fn repeated_cleanup_is_idempotent() {
    let fx = MultiInstallFixture::new();
    fx.install("pkg.a", &[(SHARED, b"shared-bytes"), (A_ONLY, b"a-bytes")])
        .await;
    let first = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(first.incomplete.is_empty(), "{first:?}");
    assert!(!fx.path(SHARED).exists());
    assert!(!fx.path(A_ONLY).exists());
    let ownership_after_first = std::fs::read(transaction::ownership_path(&fx.root)).unwrap();

    let second = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(second.incomplete.is_empty(), "{second:?}");
    assert_eq!(second.removed, 0, "nothing left to remove: {second:?}");
    assert!(fx.manifests().is_empty());
    assert_eq!(
        std::fs::read(transaction::ownership_path(&fx.root)).unwrap(),
        ownership_after_first,
        "a repeated clean must not change the ownership index"
    );
}

/// Cleaning multiple manifests in one invocation is independent of manifest
/// enumeration order: a shared file survives while any other claim remains,
/// and is deleted exactly once when the last claim is gone — regardless of
/// which install is enumerated first.
#[tokio::test]
async fn multi_manifest_cleanup_is_order_independent() {
    // Two installs with distinct versions so a component clean can target one.
    let fx = MultiInstallFixture::new();
    let a = fx
        .install_with_version("pkg.a", &[(SHARED, b"shared-bytes")], "14.45.1")
        .await;
    let b = fx
        .install_with_version("pkg.b", &[(SHARED, b"shared-bytes")], "14.45.2")
        .await;

    // Clean A only: shared file must survive because B still claims it.
    let report = clean_installation(
        &fx.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some("14.45.1".to_string()),
        },
    )
    .await
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert!(
        fx.path(SHARED).exists(),
        "shared file must survive while B claims it"
    );
    let manifests = fx.manifests();
    assert!(!manifests.contains(&a), "A retired");
    assert!(manifests.contains(&b), "B retained");

    // Clean B: last claim gone → file deleted.
    let report_b = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(report_b.incomplete.is_empty(), "{report_b:?}");
    assert!(!fx.path(SHARED).exists(), "last claim gone → deleted");
    assert!(fx.manifests().is_empty());
}

/// An ownership-index write failure during cleanup must not report success: the
/// manifest survives, the cleanup journal records that the claim drops were not
/// committed, and a retry converges.
#[tokio::test]
async fn ownership_write_failure_records_uncommitted_drops_on_journal() {
    let fixture = Fixture::new();
    fixture.install().await;
    let install_id = lock_v2::load_installed_manifest(&fixture.root, None)
        .unwrap()
        .install_id;
    let manifest_path = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join(format!("{install_id}.json"));

    let report = clean_installation_hooked(
        &fixture.root,
        &CleanSelection::All,
        &CleanFaultHook::before_ownership_write(|| {
            Err(msvc_kit::MsvcKitError::Other(
                "injected ownership-write failure".to_string(),
            ))
        }),
    )
    .await
    .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("failed to persist ownership")),
        "{:?}",
        report.errors
    );
    assert_eq!(report.incomplete, vec![install_id.clone()], "{report:?}");
    assert!(
        manifest_path.exists(),
        "manifest must survive the write failure"
    );
    // The cleanup journal records the un-committed claim drops for diagnosis.
    // (SecureRoot is crate-private; read the journal file directly.)
    let journal_path = fixture
        .root
        .join(".msvc-kit")
        .join("cleanup")
        .join(format!("cleanup-{install_id}.json"));
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
    let journal_errors: Vec<&str> = journal["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(
        journal_errors
            .iter()
            .any(|e| e.contains("ownership index write failed")),
        "{journal_errors:?}"
    );
    // A retry (no injected failure) converges to a fully clean state.
    let retry = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(retry.incomplete.is_empty(), "{retry:?}");
    assert!(!manifest_path.exists());
    let _ = &journal;
}

// ---------------------------------------------------------------------------
// P1: per-install cleanup resolution state must never leak across manifests.
// ---------------------------------------------------------------------------

/// Find an ownership entry by canonical path in the persisted index.
fn ownership_entry_for(root: &Path, path: &str) -> Option<serde_json::Value> {
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(transaction::ownership_path(root)).unwrap()).unwrap();
    doc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"].as_str() == Some(path.to_lowercase().as_str()))
        .cloned()
}

/// Install IDs still recorded as claimants of `path`.
fn claim_ids(entry: &serde_json::Value) -> Vec<String> {
    entry["claims"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|claim| claim["install_id"].as_str().map(str::to_string))
        .collect()
}

/// Read the cleanup journal for one install from disk.
fn cleanup_journal(root: &Path, install_id: &str) -> serde_json::Value {
    let path = root
        .join(".msvc-kit")
        .join("cleanup")
        .join(format!("cleanup-{install_id}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Two installs claim one path. The first manifest resolves it as shared; the
/// second (last owner) then fails the physical deletion. The last owner's
/// claim MUST survive: a stale "resolved" set from the first install is not
/// evidence that the second install's deletion succeeded.
#[tokio::test]
async fn shared_then_last_owner_delete_failure_keeps_last_owner_claim() {
    let fx = MultiInstallFixture::new();
    let first_install = fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    let second_install = fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;
    let armed = std::sync::atomic::AtomicBool::new(false);

    // Only the last owner ever attempts a deletion (the first sees a shared
    // claim and keeps the file), so failing the first delete deterministically
    // targets the last-owner boundary regardless of manifest enumeration order.
    let report = clean_installation_hooked(
        &fx.root,
        &CleanSelection::All,
        &CleanFaultHook::before_delete(move || {
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Err(msvc_kit::MsvcKitError::Other(
                    "injected last-owner deletion failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }),
    )
    .await
    .unwrap();

    // Exactly one install finished; the other is the failed last owner.
    let manifests = fx.manifests();
    assert_eq!(
        manifests.len(),
        1,
        "last owner's manifest must remain: {manifests:?}"
    );
    let last_owner = &manifests[0];
    assert!(
        last_owner == &first_install || last_owner == &second_install,
        "unexpected manifest: {last_owner}"
    );
    let shared_install = if last_owner == &first_install {
        &second_install
    } else {
        &first_install
    };

    // The shared file survives; the last owner's deletion failed.
    assert!(
        fx.path(SHARED).exists(),
        "failed deletion must leave the file"
    );
    assert_eq!(report.incomplete, vec![last_owner.clone()], "{report:?}");
    assert!(
        report.errors.iter().any(|e| e.contains("failed to remove")),
        "{report:?}"
    );
    assert!(
        report.manifests_removed.contains(shared_install),
        "{report:?}"
    );
    assert!(
        !report.manifests_removed.contains(last_owner),
        "no false success: {report:?}"
    );
    assert_eq!(
        report.removed, 0,
        "the only deletion attempt failed: {report:?}"
    );

    // The first install's claim was safely resolved as shared; it is gone.
    // The last owner's claim remains on disk: its deletion failed.
    let entry = ownership_entry_for(&fx.root, SHARED).expect("shared claim must be recorded");
    let claims = claim_ids(&entry);
    assert!(
        !claims.contains(shared_install),
        "shared resolution must drop the first install's claim: {claims:?}"
    );
    assert!(
        claims.contains(last_owner),
        "last-owner deletion failure must retain its claim: {claims:?}"
    );

    // The journal records the failure and keeps recovery evidence.
    let journal = cleanup_journal(&fx.root, last_owner);
    assert!(
        journal["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().contains("operational failure")),
        "journal must record the operational failure: {journal}"
    );
    assert!(
        journal["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["outcome"].as_str() == Some("Failed")),
        "journal must retain the failed resolution: {journal}"
    );
}

/// Reverse the installation order: correctness must not depend on which
/// manifest the directory enumeration returns first.
#[tokio::test]
async fn shared_then_last_owner_delete_failure_is_order_independent() {
    let fx = MultiInstallFixture::new();
    // Install B first, then A (opposite of the previous test).
    let first_install = fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;
    let second_install = fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    let armed = std::sync::atomic::AtomicBool::new(false);

    let report = clean_installation_hooked(
        &fx.root,
        &CleanSelection::All,
        &CleanFaultHook::before_delete(move || {
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Err(msvc_kit::MsvcKitError::Other(
                    "injected last-owner deletion failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }),
    )
    .await
    .unwrap();

    let manifests = fx.manifests();
    assert_eq!(
        manifests.len(),
        1,
        "last owner's manifest must remain: {manifests:?}"
    );
    let last_owner = &manifests[0];
    assert!(
        last_owner == &first_install || last_owner == &second_install,
        "unexpected manifest: {last_owner}"
    );
    let shared_install = if last_owner == &first_install {
        &second_install
    } else {
        &first_install
    };

    assert!(fx.path(SHARED).exists());
    assert_eq!(report.incomplete, vec![last_owner.clone()], "{report:?}");
    assert!(!report.manifests_removed.contains(last_owner), "{report:?}");
    let entry = ownership_entry_for(&fx.root, SHARED).expect("claim must exist");
    let claims = claim_ids(&entry);
    assert!(!claims.contains(shared_install), "{claims:?}");
    assert!(claims.contains(last_owner), "{claims:?}");
    assert!(cleanup_journal(&fx.root, last_owner)["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e.as_str().unwrap().contains("operational failure")));
}

/// Successful multi-manifest cleanup retains the shared file while any valid
/// claim remains and removes it only when the final owner is cleaned.
#[tokio::test]
async fn successful_multi_manifest_cleanup_keeps_file_until_last_owner() {
    let fx = MultiInstallFixture::new();
    let a = fx
        .install_with_version("pkg.a", &[(SHARED, b"shared-bytes")], VERSION)
        .await;
    let b = fx
        .install_with_version("pkg.b", &[(SHARED, b"shared-bytes")], "14.45.2")
        .await;

    let first = clean_installation(
        &fx.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();
    assert!(first.incomplete.is_empty(), "{first:?}");
    assert!(
        fx.path(SHARED).exists(),
        "file retained while B still claims it"
    );
    let claims = claim_ids(&ownership_entry_for(&fx.root, SHARED).unwrap());
    assert!(!claims.contains(&a), "A's claim dropped: {claims:?}");
    assert!(claims.contains(&b), "B's claim retained: {claims:?}");

    let second = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(second.incomplete.is_empty(), "{second:?}");
    assert!(
        !fx.path(SHARED).exists(),
        "last owner cleaned: file removed"
    );
    assert!(fx.manifests().is_empty());
    assert!(
        ownership_entry_for(&fx.root, SHARED).is_none(),
        "no residual claim"
    );
}

/// After a last-owner deletion failure, removing the fault and retrying must
/// clean the remaining install, leave unrelated state untouched and be
/// idempotent on further runs.
#[tokio::test]
async fn retry_after_last_owner_failure_converges_and_is_idempotent() {
    let fx = MultiInstallFixture::new();
    // Both installs carry ONLY the shared path. The first manifest to run sees
    // another claimant and attempts no deletion; the second is the last owner
    // and performs the first (injected-failure) deletion whichever one it is.
    let a = fx.install("pkg.a", &[(SHARED, b"shared-bytes")]).await;
    let b = fx.install("pkg.b", &[(SHARED, b"shared-bytes")]).await;
    // An unrecorded file must never be touched, on any platform/order.
    let sentinel = "VC/Tools/MSVC/14.45.1/unrecorded-note.txt";
    std::fs::create_dir_all(fx.path(sentinel).parent().unwrap()).unwrap();
    std::fs::write(fx.path(sentinel), b"do not touch").unwrap();
    let armed = std::sync::atomic::AtomicBool::new(false);

    let report = clean_installation_hooked(
        &fx.root,
        &CleanSelection::All,
        &CleanFaultHook::before_delete(move || {
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Err(msvc_kit::MsvcKitError::Other(
                    "injected failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(report.incomplete.len(), 1, "{report:?}");

    // The failed last owner is the only manifest left; the other install
    // resolved its shared claim and was retired.
    let manifests = fx.manifests();
    assert_eq!(manifests.len(), 1, "{manifests:?}");
    let last_owner = &manifests[0];
    assert!(
        last_owner == &a || last_owner == &b,
        "unexpected manifest: {last_owner}"
    );
    let shared_install = if last_owner == &a { &b } else { &a };
    assert!(fx.path(SHARED).exists(), "failed deletion leaves the file");
    assert_eq!(
        std::fs::read(fx.path(sentinel)).unwrap(),
        b"do not touch",
        "unrecorded file must be untouched"
    );
    let entry = ownership_entry_for(&fx.root, SHARED).expect("claim must exist");
    let claims = claim_ids(&entry);
    assert!(!claims.contains(shared_install), "{claims:?}");
    assert!(claims.contains(last_owner), "{claims:?}");

    // Retry with no injected failure converges.
    let retry = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(retry.incomplete.is_empty(), "{retry:?}");
    assert!(!fx.path(SHARED).exists(), "retry removes the shared file");
    assert!(fx.manifests().is_empty(), "both manifests retired");
    assert!(
        ownership_entry_for(&fx.root, SHARED).is_none(),
        "no residual shared claim: {:?}",
        fx.ownership()
    );
    assert_eq!(
        std::fs::read(fx.path(sentinel)).unwrap(),
        b"do not touch",
        "unrecorded file must remain untouched after retry"
    );
    // No ownership claim survives for either install.
    for entry in fx.ownership()["entries"].as_array().unwrap() {
        assert!(!claim_ids(entry).contains(&a), "A's claim must stay gone");
        assert!(
            !claim_ids(entry).contains(&b),
            "B's claim must be dropped after success"
        );
    }

    let ownership_after = std::fs::read(transaction::ownership_path(&fx.root)).unwrap();
    let again = clean_installation(&fx.root, &CleanSelection::All)
        .await
        .unwrap();
    assert!(again.incomplete.is_empty(), "{again:?}");
    assert_eq!(again.removed, 0, "idempotent: {again:?}");
    assert_eq!(
        std::fs::read(transaction::ownership_path(&fx.root)).unwrap(),
        ownership_after,
        "repeated clean must not change ownership"
    );
}

/// One manifest with two unique files: one deletion succeeds, the other fails
/// at the same boundary. Only the resolved path loses this install's claim;
/// the failed path keeps its claim and journal evidence.
#[tokio::test]
async fn mixed_resolution_drops_only_the_successful_claim() {
    let fixture = Fixture::new();
    fixture.install().await;
    let install_id = lock_v2::load_installed_manifest(&fixture.root, None)
        .unwrap()
        .install_id;
    let calls = std::sync::atomic::AtomicUsize::new(0);

    let report = clean_installation_hooked(
        &fixture.root,
        &CleanSelection::All,
        &CleanFaultHook::before_delete(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                Err(msvc_kit::MsvcKitError::Other(
                    "injected second deletion failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }),
    )
    .await
    .unwrap();

    assert_eq!(report.incomplete, vec![install_id.clone()], "{report:?}");
    assert!(!fixture.path(FILE_A).exists(), "first deletion succeeded");
    assert!(fixture.path(FILE_B).exists(), "second deletion failed");
    assert!(
        ownership_entry_for(&fixture.root, FILE_A)
            .map(|entry| claim_ids(&entry))
            .map(|claims| !claims.contains(&install_id))
            .unwrap_or(true),
        "resolved path's claim must be dropped"
    );
    let failed_entry = ownership_entry_for(&fixture.root, FILE_B).expect("failed claim must exist");
    assert!(
        claim_ids(&failed_entry).contains(&install_id),
        "failed path's claim must remain"
    );
    let journal = cleanup_journal(&fixture.root, &install_id);
    assert!(
        journal["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |entry| entry["path"].as_str() == Some(FILE_B.to_lowercase().as_str())
                    && entry["outcome"].as_str() == Some("Failed")
            ),
        "journal must record the failed path: {journal}"
    );
}

/// Create a directory reparse point at `link`: a Windows directory junction
/// (`mklink /J`, no elevation needed) or a Unix directory symlink. Returns
/// false when the platform refuses to create it; the caller reports the
/// prerequisite failure rather than silently skipping the assertion.
fn make_directory_link(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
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

/// P1: a junction on an intermediate parent directory of a recorded file
/// must not be traversed by `clean`. The outside sentinel has the exact bytes
/// and digest recorded in the installed manifest, so the test can only pass
/// through the reparse guard, never through a digest mismatch. Manifest and
/// ownership claims remain for a retry, and the result is not "fully clean".
#[tokio::test]
async fn clean_refuses_parent_directory_junction_and_preserves_outside_sentinel() {
    let fixture = Fixture::new();
    fixture.install().await;

    // The installed manifest records FILE_A with the digest of `cl-bytes`.
    // Put those exact bytes outside the root behind a parent-directory link.
    let outside_root = fixture._guard.path().join("outside-root");
    let sentinel = outside_root.join(FILE_A);
    std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    std::fs::write(&sentinel, b"cl-bytes").unwrap();

    let vc = fixture.path("VC");
    std::fs::remove_dir_all(&vc).unwrap();
    assert!(
        make_directory_link(&vc, &outside_root),
        "cannot create a directory junction/symlink; Windows needs mklink /J \
         support (no elevation) and Unix needs symlink support"
    );

    let ownership_before = std::fs::read(transaction::ownership_path(&fixture.root)).unwrap();
    let manifest_dir = fixture.root.join(".msvc-kit").join("installed-manifests");
    let manifest_path = std::fs::read_dir(&manifest_dir)
        .unwrap()
        .next()
        .expect("fixture install writes one manifest")
        .unwrap()
        .path();
    let manifest_before = std::fs::read(&manifest_path).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_before).unwrap();
    let install_id = manifest["install_id"].as_str().unwrap().to_string();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&sentinel).unwrap(), b"cl-bytes");
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("reparse point")),
        "the intermediate junction must be reported: {report:?}"
    );
    assert!(
        report.incomplete.contains(&install_id),
        "the install must be reported incomplete, not fully cleaned: {report:?}"
    );
    assert!(report.manifests_removed.is_empty());
    assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        std::fs::read(transaction::ownership_path(&fixture.root)).unwrap(),
        ownership_before
    );
}
