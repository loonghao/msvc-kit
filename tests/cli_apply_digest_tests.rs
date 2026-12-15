//! Regression tests for the CLI `plan apply` digest boundary.
//!
//! These tests call the same `apply_download_with_plan` helper that the CLI
//! Apply arm calls, so they prove the digest-validation-to-extraction path
//! rather than the library-level `apply_install_plan` shortcut.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use msvc_kit::downloader::hash::compute_hash;
use msvc_kit::installer::{apply_download_with_plan, InstallInfo};
use msvc_kit::{create_install_plan, Architecture, MsvcKitError, PlanOptions, PruningProfile};

const MSVC_PACKAGE_ID: &str = "Microsoft.VC.14.44.Tools.HostX64.TargetX64";
const PAYLOAD_NAME: &str = "test-payload.vsix";
const SDK_PAYLOAD_NAME: &str = "test-sdk-payload.cab";
const PAYLOAD_ENTRY: &str = "VC/Tools/apply-boundary.txt";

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
