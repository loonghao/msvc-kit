//! Regression tests for the CLI `plan apply` digest boundary.
//!
//! These tests call the same `apply_download_with_plan` helper that the CLI
//! Apply arm calls, so they prove the digest-validation-to-extraction path
//! rather than the library-level `apply_install_plan` shortcut.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use msvc_kit::downloader::hash::compute_hash;
use msvc_kit::installer::msi::{set_msi_extraction_hook, MsiExtractionHookGuard};
use msvc_kit::installer::{
    apply_download_with_plan, InstallInfo, InstalledManifest, INSTALLED_MANIFEST_SCHEMA,
};
use msvc_kit::{
    create_install_plan, Architecture, InstallPlanDocument, MsvcKitError, PlanOptions,
    PruningProfile,
};

const MSVC_PACKAGE_ID: &str = "Microsoft.VC.14.44.Tools.HostX64.TargetX64";
const PAYLOAD_NAME: &str = "test-payload.vsix";
const SDK_PAYLOAD_NAME: &str = "test-sdk-payload.cab";
const PAYLOAD_ENTRY: &str = "VC/Tools/apply-boundary.txt";
const SDK_MSI_NAME: &str = "test-sdk-payload.msi";
const OPTIONAL_SDK_MSI_NAME: &str =
    "Application Verifier x64 External Package (DesktopEditions)-x64_en-us.msi";
/// A realistic SDK destination: the short-path MSI workspace exists exactly
/// because these Reference/WinMD paths approach MAX_PATH.
const SDK_MSI_ENTRY: &str = "Windows Kits/10/Redist/10.0.26100.0/ucrt/DLLs/x64/ucrtbase.dll";
const SDK_MSI_OUTPUT: &[u8] = b"deterministic SDK MSI payload output";

fn payload_bytes(name: &str) -> Vec<u8> {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(file.path()).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file(PAYLOAD_ENTRY, options).unwrap();
    use std::io::Write as _;
    zip.write_all(name.as_bytes()).unwrap();
    zip.finish().unwrap();
    std::fs::read(file.path()).unwrap()
}

fn manifest_body(payload_name: &str, url: &str, sha: &str, size: u64, with_sdk: bool) -> String {
    let mut packages = vec![serde_json::json!({
        "id": MSVC_PACKAGE_ID,
        "version": "14.44.34823",
        "type": "VSIX",
        "chip": null,
        "language": null,
        "payloads": [{
            "fileName": payload_name,
            "url": url,
            "sha256": sha,
            "size": size,
        }],
        "dependencies": {},
        "machineArch": null,
        "productArch": null,
    })];
    if with_sdk {
        packages.push(serde_json::json!({
            "id": "Win10SDK_10.0.26100.0_x64",
            "version": "10.0.26100.0",
            "type": "SDK",
            "chip": "x64",
            "language": null,
            "payloads": [{
                "fileName": payload_name,
                "url": url,
                "sha256": sha,
                "size": size,
            }],
            "dependencies": {},
            "machineArch": null,
            "productArch": null,
        }));
    }
    serde_json::json!({
        "manifestVersion": "1.0",
        "packages": packages,
    })
    .to_string()
}

async fn serve_manifests(server: &mut mockito::Server, manifest: &str) -> String {
    let manifest_sha = compute_hash(manifest.as_bytes());
    let channel = serde_json::json!({
        "manifestVersion": "1.1",
        "info": {"productDisplayVersion": "17.14"},
        "channelItems": [{
            "id": "Microsoft.VisualStudio.Manifests.VisualStudio",
            "version": "17.14",
            "type": "Manifest",
            "payloads": [{
                "fileName": "VisualStudio.vsman",
                "url": format!("{}/manifest", server.url()),
                "size": 1,
                "sha256": manifest_sha,
            }],
        }],
    })
    .to_string();
    let _channel = server
        .mock("GET", "/channel")
        .with_body(&channel)
        .create_async()
        .await;
    let _vsman = server
        .mock("GET", "/manifest")
        .with_body(manifest)
        .create_async()
        .await;
    format!("{}/channel", server.url())
}

fn plan_options(selector: &str, cache_dir: &Path, target_root: &Path) -> PlanOptions {
    PlanOptions {
        msvc_version: Some("14.44".to_string()),
        sdk_version: None,
        target_dir: target_root.to_path_buf(),
        arch: Architecture::X64,
        host_arch: Some(Architecture::X64),
        vs_channel: Some(selector.to_string()),
        include_components: vec![],
        exclude_patterns: vec![],
        manifest_cache_dir: cache_dir.to_path_buf(),
        include_msvc: true,
        include_sdk: false,
    }
}

fn sdk_plan_options(selector: &str, cache_dir: &Path, target_root: &Path) -> PlanOptions {
    PlanOptions {
        include_msvc: false,
        include_sdk: true,
        sdk_version: Some("10.0.26100.0".to_string()),
        ..plan_options(selector, cache_dir, target_root)
    }
}

fn install_info(target: &Path, files: Vec<PathBuf>) -> InstallInfo {
    InstallInfo {
        component_type: "msvc".to_string(),
        version: "14.44.34823".to_string(),
        install_path: target.to_path_buf(),
        downloaded_files: files,
        arch: Architecture::X64,
    }
}

fn sdk_install_info(target: &Path, files: Vec<PathBuf>) -> InstallInfo {
    InstallInfo {
        component_type: "sdk".to_string(),
        version: "10.0.26100.0".to_string(),
        install_path: target.to_path_buf(),
        downloaded_files: files,
        arch: Architecture::X64,
    }
}

/// The production SDK download directory: `downloads/sdk/{build}_{target}`.
fn sdk_payload_path(target: &Path, name: &str) -> PathBuf {
    target
        .join("downloads")
        .join("sdk")
        .join("26100_x64")
        .join(name)
}

/// One call observed at the MSI extraction boundary.
#[derive(Debug, Clone)]
struct MsiInvocation {
    msi_path: PathBuf,
    target_dir: PathBuf,
    expected_sha256: Option<String>,
    actual_sha256: String,
}

/// Install the controlled MSI extraction runner for the current thread.
///
/// The runner records the payload path, the extraction target and the
/// official digest forwarded by transaction staging, verifies the bytes it
/// received against that digest, and produces a minimal deterministic SDK
/// tree in the extraction target (the short-path MSI workspace on Windows).
/// No Windows Installer service is invoked.
fn record_msi_extraction() -> (Arc<Mutex<Vec<MsiInvocation>>>, MsiExtractionHookGuard) {
    let invocations = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&invocations);
    let guard = set_msi_extraction_hook(Arc::new(
        move |msi_path: &Path,
              target_dir: &Path,
              expected_sha256: Option<&str>|
              -> msvc_kit::Result<()> {
            let bytes = std::fs::read(msi_path)?;
            sink.lock().unwrap().push(MsiInvocation {
                msi_path: msi_path.to_path_buf(),
                target_dir: target_dir.to_path_buf(),
                expected_sha256: expected_sha256.map(str::to_string),
                actual_sha256: compute_hash(&bytes),
            });
            let output = target_dir.join(SDK_MSI_ENTRY);
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&output, SDK_MSI_OUTPUT)?;
            Ok(())
        },
    ));
    (invocations, guard)
}

/// A complete SDK MSI Apply fixture: served manifest, generated plan, and a
/// downloaded payload at the production downloader path.
struct SdkMsiApplyFixture {
    _cache: tempfile::TempDir,
    _root: tempfile::TempDir,
    target: PathBuf,
    plan: InstallPlanDocument,
    payload_path: PathBuf,
    digest: String,
}

async fn sdk_msi_apply_fixture(
    server: &mut mockito::Server,
    payload_name: &str,
    manifest_bytes: &[u8],
    stored_bytes: &[u8],
) -> SdkMsiApplyFixture {
    let digest = compute_hash(manifest_bytes);
    let manifest = manifest_body(
        payload_name,
        &format!("{}/payload", server.url()),
        &digest,
        manifest_bytes.len() as u64,
        true,
    );
    let selector = serve_manifests(server, &manifest).await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&sdk_plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = sdk_payload_path(&target, payload_name);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, stored_bytes).unwrap();

    SdkMsiApplyFixture {
        _cache: cache,
        _root: root,
        target,
        plan,
        payload_path,
        digest,
    }
}

fn read_installed_manifest(target: &Path) -> InstalledManifest {
    let dir = target.join(".msvc-kit").join("installed-manifests");
    let path = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .expect("an installed manifest is written by commit");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn read_ownership(target: &Path) -> serde_json::Value {
    let path = target.join(".msvc-kit").join("ownership.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// A normal apply through the shared CLI boundary installs the verified
/// payload and passes the official digest to the transaction.
#[tokio::test]
async fn cli_apply_msvc_with_matching_digest_installs() {
    let mut server = mockito::Server::new_async().await;
    let bytes = payload_bytes(PAYLOAD_NAME);
    let digest = compute_hash(&bytes);
    let manifest = manifest_body(
        PAYLOAD_NAME,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        false,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("msvc")
        .join("14_44_x64_x64")
        .join(PAYLOAD_NAME);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, &bytes).unwrap();
    let digests = HashMap::from([(payload_path.clone(), digest.clone())]);
    let mut info = install_info(&target, vec![payload_path]);

    apply_download_with_plan("msvc", &mut info, &digests, &plan, PruningProfile::Full)
        .await
        .unwrap();
    assert!(target.join(PAYLOAD_ENTRY).is_file());
}

/// The SDK branch of the CLI Apply boundary installs with a matching digest.
#[tokio::test]
async fn cli_apply_sdk_with_matching_digest_installs() {
    let mut server = mockito::Server::new_async().await;
    let bytes = payload_bytes(SDK_PAYLOAD_NAME);
    let digest = compute_hash(&bytes);
    let manifest = manifest_body(
        SDK_PAYLOAD_NAME,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        true,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&sdk_plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("sdk")
        .join("10_0_26100_0")
        .join(SDK_PAYLOAD_NAME);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, &bytes).unwrap();
    let digests = HashMap::from([(payload_path.clone(), digest)]);
    let mut info = install_info(&target, vec![payload_path.clone()]);

    // A CAB payload is retained as SDK source media rather than extracted,
    // so this assertion is platform-independent: it proves the SDK branch
    // accepts a plan-matching official digest through the shared boundary.
    apply_download_with_plan("sdk", &mut info, &digests, &plan, PruningProfile::Full)
        .await
        .unwrap();
    assert!(payload_path.exists());
}

/// Tampered bytes are rejected at plan verification before extraction can
/// mutate the install root.
#[tokio::test]
async fn cli_apply_rejects_bytes_that_disagree_with_plan_digest() {
    let mut server = mockito::Server::new_async().await;
    let bytes = payload_bytes(PAYLOAD_NAME);
    let digest = compute_hash(&bytes);
    let manifest = manifest_body(
        PAYLOAD_NAME,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        false,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("msvc")
        .join("14_44_x64_x64")
        .join(PAYLOAD_NAME);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, b"tampered").unwrap();
    let digests = HashMap::from([(payload_path.clone(), digest)]);
    let mut info = install_info(&target, vec![payload_path]);

    let error = apply_download_with_plan("msvc", &mut info, &digests, &plan, PruningProfile::Full)
        .await
        .unwrap_err();
    assert!(matches!(error, MsvcKitError::HashMismatch { .. }));
    assert!(!target.join(PAYLOAD_ENTRY).exists());
}

/// A downloader digest map with no entry for a payload must fail closed even
/// when the bytes themselves match the plan.
#[tokio::test]
async fn cli_apply_fails_closed_on_missing_digest_map_entry() {
    let mut server = mockito::Server::new_async().await;
    let bytes = payload_bytes(PAYLOAD_NAME);
    let digest = compute_hash(&bytes);
    let manifest = manifest_body(
        PAYLOAD_NAME,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        false,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("msvc")
        .join("14_44_x64_x64")
        .join(PAYLOAD_NAME);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, &bytes).unwrap();
    let mut info = install_info(&target, vec![payload_path]);

    let error = apply_download_with_plan(
        "msvc",
        &mut info,
        &HashMap::new(),
        &plan,
        PruningProfile::Full,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("official downloader digest"),
        "unexpected error: {error}"
    );
    assert!(!target.join(PAYLOAD_ENTRY).exists());
}

/// A downloader digest that disagrees with the plan must be rejected before
/// extraction, even when the bytes match the plan.
#[tokio::test]
async fn cli_apply_rejects_downloader_digest_disagreeing_with_plan() {
    let mut server = mockito::Server::new_async().await;
    let bytes = payload_bytes(PAYLOAD_NAME);
    let digest = compute_hash(&bytes);
    let manifest = manifest_body(
        PAYLOAD_NAME,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        false,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("msvc")
        .join("14_44_x64_x64")
        .join(PAYLOAD_NAME);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, &bytes).unwrap();
    let bad_digest = "a".repeat(64);
    let digests = HashMap::from([(payload_path.clone(), bad_digest)]);
    let mut info = install_info(&target, vec![payload_path]);

    let error = apply_download_with_plan("msvc", &mut info, &digests, &plan, PruningProfile::Full)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("disagrees with plan digest"),
        "unexpected error: {error}"
    );
    assert!(!target.join(PAYLOAD_ENTRY).exists());
}

/// An MSI payload with no official digest must be refused at extraction.
/// This maps directly to the old CLI Apply defect: it passed an empty digest
/// map into the transaction, so every MSI payload was rejected.
#[tokio::test]
async fn cli_apply_rejects_msi_without_official_digest_at_extraction() {
    let mut server = mockito::Server::new_async().await;
    let bytes = b"not a real msi".to_vec();
    let digest = compute_hash(&bytes);
    let msi_name = "test-payload.msi";
    let manifest = manifest_body(
        msi_name,
        &format!("{}/payload", server.url()),
        &digest,
        bytes.len() as u64,
        false,
    );
    let selector = serve_manifests(&mut server, &manifest).await;
    let _payload = server
        .mock("GET", "/payload")
        .with_body(&bytes)
        .expect(1)
        .create_async()
        .await;

    let cache = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    let plan = create_install_plan(&plan_options(&selector, cache.path(), &target))
        .await
        .unwrap();
    let payload_path = target
        .join("downloads")
        .join("msvc")
        .join("14_44_x64_x64")
        .join(msi_name);
    std::fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    std::fs::write(&payload_path, &bytes).unwrap();

    // Empty digest map reproduces the old CLI behavior exactly.
    let mut info = install_info(&target, vec![payload_path]);
    let error = apply_download_with_plan(
        "msvc",
        &mut info,
        &HashMap::new(),
        &plan,
        PruningProfile::Full,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("official downloader digest"),
        "unexpected error: {error}"
    );
    assert!(!target.join(PAYLOAD_ENTRY).exists());
}

/// An SDK MSI with a matching official digest must reach the MSI extraction
/// boundary and its staged output must be committed into the install root.
///
/// The existing `cli_apply_sdk_with_matching_digest_installs` uses a CAB
/// payload, which `classify_sdk_payload_for_extraction` classifies as
/// `KeepSourceMedia`: it never enters extraction, so it cannot prove the MSI
/// staging route. This test pins a real SDK MSI payload (`.msi`, non-optional
/// filename), so the only way the controlled runner can be invoked is through
/// the digest-aware transaction staging path.
#[tokio::test]
async fn cli_apply_sdk_msi_with_matching_digest_stages_and_commits() {
    let (invocations, _hook) = record_msi_extraction();
    let mut server = mockito::Server::new_async().await;
    let bytes: &[u8] = b"controlled SDK MSI fixture bytes";
    let fixture = sdk_msi_apply_fixture(&mut server, SDK_MSI_NAME, bytes, bytes).await;

    // The generated plan pins the MSI with exactly the official digest.
    let planned = fixture
        .plan
        .resolved
        .payloads
        .iter()
        .find(|payload| payload.file_name == SDK_MSI_NAME)
        .expect("SDK MSI is pinned by the plan");
    assert_eq!(planned.component, "sdk");
    assert_eq!(planned.kind, "msi");
    assert_eq!(planned.sha256.as_deref(), Some(fixture.digest.as_str()));

    let digests = HashMap::from([(fixture.payload_path.clone(), fixture.digest.clone())]);
    let mut info = sdk_install_info(&fixture.target, vec![fixture.payload_path.clone()]);

    apply_download_with_plan(
        "sdk",
        &mut info,
        &digests,
        &fixture.plan,
        PruningProfile::Full,
    )
    .await
    .unwrap();

    let recorded = invocations.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        1,
        "the SDK MSI must reach the MSI extraction boundary exactly once"
    );
    let invocation = &recorded[0];
    assert_eq!(invocation.msi_path, fixture.payload_path);
    assert!(
        !invocation.target_dir.as_os_str().is_empty(),
        "the MSI runner must receive an extraction directory"
    );
    assert_eq!(
        invocation.expected_sha256.as_deref(),
        Some(fixture.digest.as_str()),
        "the runner must receive the official digest from the plan"
    );
    assert_eq!(
        invocation.actual_sha256, fixture.digest,
        "the bytes at the MSI boundary must be the verified official payload"
    );

    // The staged output is committed into the installation root.
    let committed = fixture.target.join(SDK_MSI_ENTRY);
    assert!(
        committed.is_file(),
        "staged SDK MSI output must be committed at {}",
        committed.display()
    );
    assert_eq!(std::fs::read(&committed).unwrap(), SDK_MSI_OUTPUT);

    // The installed manifest describes the committed file and its source MSI.
    let manifest = read_installed_manifest(&fixture.target);
    assert_eq!(manifest.schema, INSTALLED_MANIFEST_SCHEMA);
    let selection = manifest
        .selection
        .as_ref()
        .expect("SDK manifest carries its selection");
    assert_eq!(selection.component, "sdk");
    assert_eq!(selection.version, "10.0.26100.0");
    let entry = manifest
        .files
        .iter()
        .find(|file| file.path == SDK_MSI_ENTRY)
        .expect("the committed MSI output is recorded in the installed manifest");
    assert_eq!(entry.sha256, compute_hash(SDK_MSI_OUTPUT));
    assert_eq!(entry.size, SDK_MSI_OUTPUT.len() as u64);
    assert_eq!(manifest.payloads.len(), 1);
    assert_eq!(manifest.payloads[0].file_name, SDK_MSI_NAME);
    assert_eq!(manifest.payloads[0].sha256, fixture.digest);

    // Ownership metadata names the same install and digest.
    let ownership = read_ownership(&fixture.target);
    assert_eq!(ownership["schema"], "msvc-kit.ownership.v2");
    let key = SDK_MSI_ENTRY.to_lowercase();
    let owned = ownership["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == key.as_str())
        .expect("the committed MSI output is owned by the install");
    assert_eq!(owned["sha256"], compute_hash(SDK_MSI_OUTPUT));
    assert!(
        owned["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|claim| claim["install_id"] == manifest.install_id),
        "ownership must carry the transaction's install id"
    );
}

/// A missing digest-map entry for an SDK MSI must fail closed before the MSI
/// extraction boundary, even when the bytes themselves match the plan.
#[tokio::test]
async fn cli_apply_sdk_msi_with_missing_digest_map_entry_is_rejected_before_runner() {
    let (invocations, _hook) = record_msi_extraction();
    let mut server = mockito::Server::new_async().await;
    let bytes: &[u8] = b"controlled SDK MSI fixture bytes";
    let fixture = sdk_msi_apply_fixture(&mut server, SDK_MSI_NAME, bytes, bytes).await;
    let mut info = sdk_install_info(&fixture.target, vec![fixture.payload_path.clone()]);

    let error = apply_download_with_plan(
        "sdk",
        &mut info,
        &HashMap::new(),
        &fixture.plan,
        PruningProfile::Full,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("official downloader digest"),
        "unexpected error: {error}"
    );
    assert!(
        invocations.lock().unwrap().is_empty(),
        "the MSI runner must not run when the digest map has no entry"
    );
    assert!(!fixture.target.join(SDK_MSI_ENTRY).exists());
}

/// A downloader digest that disagrees with the plan must be rejected before
/// the MSI extraction boundary.
#[tokio::test]
async fn cli_apply_sdk_msi_with_downloader_digest_disagreeing_with_plan_is_rejected_before_runner()
{
    let (invocations, _hook) = record_msi_extraction();
    let mut server = mockito::Server::new_async().await;
    let bytes: &[u8] = b"controlled SDK MSI fixture bytes";
    let fixture = sdk_msi_apply_fixture(&mut server, SDK_MSI_NAME, bytes, bytes).await;
    let digests = HashMap::from([(fixture.payload_path.clone(), "a".repeat(64))]);
    let mut info = sdk_install_info(&fixture.target, vec![fixture.payload_path.clone()]);

    let error = apply_download_with_plan(
        "sdk",
        &mut info,
        &digests,
        &fixture.plan,
        PruningProfile::Full,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("disagrees with plan digest"),
        "unexpected error: {error}"
    );
    assert!(
        invocations.lock().unwrap().is_empty(),
        "the MSI runner must not run when the downloader digest disagrees with the plan"
    );
    assert!(!fixture.target.join(SDK_MSI_ENTRY).exists());
}

/// Bytes that disagree with the plan must be rejected before extraction or
/// any installation mutation.
#[tokio::test]
async fn cli_apply_sdk_msi_with_bytes_disagreeing_with_plan_is_rejected_before_extraction() {
    let (invocations, _hook) = record_msi_extraction();
    let mut server = mockito::Server::new_async().await;
    let manifest_bytes: &[u8] = b"controlled SDK MSI fixture bytes";
    let fixture =
        sdk_msi_apply_fixture(&mut server, SDK_MSI_NAME, manifest_bytes, b"tampered bytes").await;
    let digests = HashMap::from([(fixture.payload_path.clone(), fixture.digest.clone())]);
    let mut info = sdk_install_info(&fixture.target, vec![fixture.payload_path.clone()]);

    let error = apply_download_with_plan(
        "sdk",
        &mut info,
        &digests,
        &fixture.plan,
        PruningProfile::Full,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MsvcKitError::HashMismatch { .. }),
        "expected a hash mismatch, got: {error}"
    );
    assert!(
        invocations.lock().unwrap().is_empty(),
        "the MSI runner must not run for a payload that fails digest verification"
    );
    assert!(!fixture.target.join(SDK_MSI_ENTRY).exists());
    assert!(
        !fixture
            .target
            .join(".msvc-kit")
            .join("installed-manifests")
            .exists(),
        "a rejected payload must not leave a committed manifest"
    );
}

/// Optional SDK MSIs keep following the existing skip policy: they are not
/// extracted and the MSI runner is never invoked.
#[tokio::test]
async fn cli_apply_optional_sdk_msi_follows_skip_policy() {
    let (invocations, _hook) = record_msi_extraction();
    let mut server = mockito::Server::new_async().await;
    let bytes: &[u8] = b"optional SDK MSI fixture bytes";
    let fixture = sdk_msi_apply_fixture(&mut server, OPTIONAL_SDK_MSI_NAME, bytes, bytes).await;
    let digests = HashMap::from([(fixture.payload_path.clone(), fixture.digest.clone())]);
    let mut info = sdk_install_info(&fixture.target, vec![fixture.payload_path.clone()]);

    apply_download_with_plan(
        "sdk",
        &mut info,
        &digests,
        &fixture.plan,
        PruningProfile::Full,
    )
    .await
    .unwrap();

    assert!(
        invocations.lock().unwrap().is_empty(),
        "an optional SDK MSI must never reach the MSI runner"
    );
    assert!(
        !fixture.target.join(SDK_MSI_ENTRY).exists(),
        "an optional SDK MSI must not be extracted"
    );
}
