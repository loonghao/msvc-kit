use std::sync::Arc;

use super::progress::NoopProgressHandler;

fn payload_package(url: String, bytes: &[u8]) -> super::Package {
    super::Package {
        id: "fixture".into(),
        version: "1".into(),
        package_type: "fixture".into(),
        chip: None,
        total_size: bytes.len() as u64,
        payloads: vec![super::PackagePayload {
            file_name: "fixture.vsix".into(),
            url,
            size: bytes.len() as u64,
            sha256: Some(super::hash::compute_hash(bytes)),
        }],
    }
}

fn fixture_downloader(verify_hashes: bool) -> super::common::CommonDownloader {
    super::common::CommonDownloader::with_client(
        super::DownloadOptions::builder()
            .verify_hashes(verify_hashes)
            .build(),
        reqwest::Client::new(),
    )
    .with_progress_handler(Arc::new(NoopProgressHandler))
}

/// Total HTTP requests a payload may generate: one initial try plus one per retry.
fn download_total_attempts() -> usize {
    crate::constants::download::MAX_RETRIES + 1
}

#[tokio::test]
async fn altered_cached_bytes_are_rehashed_even_when_index_hash_matches() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("correct")
        .expect(2)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let package = payload_package(format!("{}/payload", server.url()), b"correct");
    let downloader = fixture_downloader(true);
    downloader
        .download_packages(std::slice::from_ref(&package), root.path(), "fixture")
        .await
        .unwrap();
    std::fs::write(root.path().join("fixture.vsix"), b"altered").unwrap();
    downloader
        .download_packages(&[package], root.path(), "fixture")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        b"correct"
    );
    mock.assert_async().await;
}

#[tokio::test]
async fn source_url_changes_require_a_new_download_with_verification_disabled() {
    let mut server = mockito::Server::new_async().await;
    let first = server
        .mock("GET", "/first")
        .with_body("data")
        .expect(1)
        .create_async()
        .await;
    let second = server
        .mock("GET", "/second")
        .with_body("data")
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let downloader = fixture_downloader(false);
    downloader
        .download_packages(
            &[payload_package(format!("{}/first", server.url()), b"data")],
            root.path(),
            "fixture",
        )
        .await
        .unwrap();
    downloader
        .download_packages(
            &[payload_package(format!("{}/second", server.url()), b"data")],
            root.path(),
            "fixture",
        )
        .await
        .unwrap();
    first.assert_async().await;
    second.assert_async().await;
}

#[tokio::test]
async fn rejected_download_preserves_the_previous_final_file() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("bad")
        .expect(download_total_attempts())
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("fixture.vsix"), b"old").unwrap();
    let package = payload_package(format!("{}/payload", server.url()), b"new");
    let result = fixture_downloader(true)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("fixture.vsix"), "{error}");
    assert!(
        error.contains("did not match its expected SHA256"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        b"old"
    );
    assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".tmp")));
    mock.assert_async().await;
}

#[tokio::test]
async fn payload_size_is_checked_even_when_hash_verification_is_disabled() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("short")
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let package = payload_package(format!("{}/payload", server.url()), b"longer");
    let result = fixture_downloader(false)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    assert!(result.unwrap_err().to_string().contains("Size mismatch"));
    assert!(!root.path().join("fixture.vsix").exists());
    mock.assert_async().await;
}

#[tokio::test]
async fn authoritative_digest_allows_stale_manifest_size_and_reuses_verified_cache() {
    let mut server = mockito::Server::new_async().await;
    let bytes = b"signed payload";
    let mock = server
        .mock("GET", "/payload")
        .with_body(bytes)
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let mut package = payload_package(format!("{}/payload", server.url()), bytes);
    package.payloads[0].size = 3;
    let downloader = fixture_downloader(true);
    downloader
        .download_packages(std::slice::from_ref(&package), root.path(), "fixture")
        .await
        .unwrap();
    {
        let mut index = super::DownloadIndex::load(&root.path().join("index.db"))
            .await
            .unwrap();
        let mut entry = index.get_entry("fixture.vsix").await.unwrap().unwrap();
        assert_eq!(entry.size, 3, "Retain the declared source size");
        assert_eq!(entry.bytes_downloaded, bytes.len() as u64);
        assert!(entry.hash_verified);
        // An older cache index recorded the manifest's size as downloaded bytes.
        entry.bytes_downloaded = entry.size;
        index.upsert_entry(&entry).await.unwrap();
    }
    downloader
        .download_packages(&[package], root.path(), "fixture")
        .await
        .unwrap();
    let index = super::DownloadIndex::load(&root.path().join("index.db"))
        .await
        .unwrap();
    let entry = index.get_entry("fixture.vsix").await.unwrap().unwrap();
    assert_eq!(entry.bytes_downloaded, bytes.len() as u64);
    assert_eq!(std::fs::read(&entry.local_path).unwrap(), bytes);
    mock.assert_async().await;
}

#[tokio::test]
async fn matching_authoritative_digest_adopts_unindexed_cache_with_stale_size() {
    let root = tempfile::tempdir().unwrap();
    let bytes = b"signed payload";
    std::fs::write(root.path().join("fixture.vsix"), bytes).unwrap();
    let mut package = payload_package("http://127.0.0.1:1/not-requested".into(), bytes);
    package.payloads[0].size = 3;
    fixture_downloader(true)
        .download_packages(&[package], root.path(), "fixture")
        .await
        .unwrap();
    let index = super::DownloadIndex::load(&root.path().join("index.db"))
        .await
        .unwrap();
    let entry = index.get_entry("fixture.vsix").await.unwrap().unwrap();
    assert_eq!(entry.bytes_downloaded, bytes.len() as u64);
    assert!(entry.hash_verified);
}

#[tokio::test]
async fn stale_size_never_overrides_a_mismatched_authoritative_digest() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("malicious larger payload")
        .expect(download_total_attempts())
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("fixture.vsix"), b"old").unwrap();
    let package = payload_package(format!("{}/payload", server.url()), b"new");
    let result = fixture_downloader(true)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("fixture.vsix"), "{error}");
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        b"old"
    );
    mock.assert_async().await;
}

#[tokio::test]
async fn missing_authoritative_digest_fails_before_network_with_verification_enabled() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("larger payload")
        .expect(0)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let mut package = payload_package(format!("{}/payload", server.url()), b"new");
    package.payloads[0].sha256 = None;
    let result = fixture_downloader(true)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("official payload SHA256"));
    assert!(!root.path().join("fixture.vsix").exists());
    mock.assert_async().await;
}

#[tokio::test]
async fn forged_index_hash_cannot_substitute_for_missing_official_digest() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("correct")
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let mut package = payload_package(format!("{}/payload", server.url()), b"correct");
    package.payloads[0].sha256 = None;
    fixture_downloader(false)
        .download_packages(std::slice::from_ref(&package), root.path(), "fixture")
        .await
        .unwrap();
    let path = root.path().join("fixture.vsix");
    std::fs::write(&path, b"altered").unwrap();
    let mut index = super::DownloadIndex::load(&root.path().join("index.db"))
        .await
        .unwrap();
    index
        .mark_completed(
            &package.payloads[0],
            path,
            Some(super::hash::compute_hash(b"altered")),
        )
        .await
        .unwrap();
    drop(index);
    let result = fixture_downloader(true)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("official payload SHA256"));
    mock.assert_async().await;
}

#[tokio::test]
async fn verification_disabled_cannot_reuse_a_size_exception_from_verified_cache() {
    let mut server = mockito::Server::new_async().await;
    let bytes = b"signed payload";
    let mock = server
        .mock("GET", "/payload")
        .with_body(bytes)
        .expect(2)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let mut package = payload_package(format!("{}/payload", server.url()), bytes);
    package.payloads[0].size = 3;
    fixture_downloader(true)
        .download_packages(std::slice::from_ref(&package), root.path(), "fixture")
        .await
        .unwrap();
    let result = fixture_downloader(false)
        .download_packages(&[package], root.path(), "fixture")
        .await;
    assert!(result.unwrap_err().to_string().contains("Size mismatch"));
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        bytes
    );
    mock.assert_async().await;
}

#[tokio::test]
async fn simultaneous_cache_users_serialize_before_opening_the_database() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/payload")
        .with_body("data")
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let packages = [payload_package(
        format!("{}/payload", server.url()),
        b"data",
    )];
    let first = fixture_downloader(true);
    let second = fixture_downloader(true);
    let (first_result, second_result) = tokio::join!(
        first.download_packages(&packages, root.path(), "fixture"),
        second.download_packages(&packages, root.path(), "fixture")
    );
    assert!(first_result.is_ok(), "{first_result:?}");
    assert!(second_result.is_ok(), "{second_result:?}");
    assert!(!root.path().join("index.db.bak").exists());
    mock.assert_async().await;
}

#[tokio::test]
async fn an_already_open_index_is_not_renamed_as_corrupted() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("index.db");
    let first = super::DownloadIndex::load(&path).await.unwrap();
    let second = super::DownloadIndex::load(&path).await;
    assert!(second.is_err());
    assert!(path.exists());
    assert!(!path.with_extension("db.bak").exists());
    assert!(first.get_entry("missing").await.unwrap().is_none());
}

#[tokio::test]
async fn truncated_body_restarts_the_outer_http_attempt_and_publishes_only_complete_bytes() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/payload", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        for body in ["da", "data"] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = [0u8; 4096];
            let received = socket.read(&mut request).unwrap();
            assert!(received > 0, "Retry server received an empty HTTP request");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    fixture_downloader(true)
        .download_packages(&[payload_package(url, b"data")], root.path(), "fixture")
        .await
        .unwrap();
    worker.join().unwrap();
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        b"data"
    );
}

/// Test helper to create a simple progress handler for testing
#[allow(dead_code)]
pub fn test_progress_handler() -> Arc<dyn super::progress::ProgressHandler> {
    Arc::new(NoopProgressHandler)
}

#[tokio::test]
async fn download_options_builder_works() {
    use super::DownloadOptions;
    use crate::version::Architecture;

    let options = DownloadOptions::builder()
        .target_dir("/tmp/test")
        .arch(Architecture::X64)
        .parallel_downloads(8)
        .verify_hashes(false)
        .build();

    assert_eq!(options.target_dir.to_str().unwrap(), "/tmp/test");
    assert_eq!(options.arch, Architecture::X64);
    assert_eq!(options.parallel_downloads, 8);
    assert!(!options.verify_hashes);
}

#[tokio::test]
async fn download_options_default_values() {
    use super::DownloadOptions;
    use crate::constants::download::DEFAULT_PARALLEL_DOWNLOADS;

    let options = DownloadOptions::default();

    assert!(options.msvc_version.is_none());
    assert!(options.sdk_version.is_none());
    assert!(options.verify_hashes);
    assert_eq!(options.parallel_downloads, DEFAULT_PARALLEL_DOWNLOADS);
    assert!(options.http_client.is_none());
    assert!(options.progress_handler.is_none());
    assert!(options.cache_manager.is_none());
}

#[tokio::test]
async fn download_options_builder_with_cache_manager() {
    use super::DownloadOptions;
    use crate::version::Architecture;

    // Test that cache_manager can be set through builder
    let options = DownloadOptions::builder()
        .target_dir("/tmp/test")
        .arch(Architecture::X64)
        .build();

    assert!(options.cache_manager.is_none());
}

#[tokio::test]
async fn http_client_config_default() {
    use super::http::HttpClientConfig;
    use crate::constants::USER_AGENT;

    let config = HttpClientConfig::default();

    assert_eq!(config.user_agent, USER_AGENT);
    assert!(config.connect_timeout.is_some());
    assert!(config.timeout.is_some());
}

#[tokio::test]
async fn create_http_client_works() {
    use super::http::create_http_client;

    let client = create_http_client();
    // Just verify it doesn't panic
    let _ = client;
}

#[tokio::test]
async fn create_http_client_with_config_works() {
    use super::http::{create_http_client_with_config, HttpClientConfig};
    use std::time::Duration;

    let config = HttpClientConfig {
        user_agent: "test-agent/1.0".to_string(),
        connect_timeout: Some(Duration::from_secs(10)),
        timeout: Some(Duration::from_secs(60)),
    };

    let client = create_http_client_with_config(&config);
    // Just verify it doesn't panic
    let _ = client;
}

#[tokio::test]
async fn common_downloader_with_cache_manager() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::traits::FileSystemCacheManager;
    use super::DownloadOptions;

    let options = DownloadOptions::default();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client);

    // Initially no cache manager
    assert!(downloader.cache_manager.is_none());

    // Set a cache manager
    let temp_dir = tempfile::TempDir::new().unwrap();
    let cache_mgr = FileSystemCacheManager::new(temp_dir.path());
    let downloader = downloader.with_cache_manager(std::sync::Arc::new(cache_mgr));

    assert!(downloader.cache_manager.is_some());
}

#[tokio::test]
async fn manifest_cache_dir_with_custom_cache_manager() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::traits::FileSystemCacheManager;
    use super::DownloadOptions;

    let temp_dir = tempfile::TempDir::new().unwrap();
    let cache_mgr = FileSystemCacheManager::new(temp_dir.path());

    let options = DownloadOptions::default();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client)
        .with_cache_manager(std::sync::Arc::new(cache_mgr));

    // When a custom cache manager is set, manifest_cache_dir should use its cache_dir/manifests
    let cache_dir = downloader.manifest_cache_dir();
    assert_eq!(cache_dir, temp_dir.path().join("manifests"));
}

#[tokio::test]
async fn manifest_cache_dir_from_download_options() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::DownloadOptions;

    let temp_dir = tempfile::TempDir::new().unwrap();
    let configured = temp_dir.path().join("manifests");

    let options = DownloadOptions::builder()
        .manifest_cache_dir(&configured)
        .build();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client);

    // The configured directory is used instead of the platform default.
    assert_eq!(downloader.manifest_cache_dir(), configured);
}

#[tokio::test]
async fn with_configured_manifest_cache_dir_preserves_explicit_directory() {
    use super::DownloadOptions;

    let configured = tempfile::TempDir::new().unwrap();
    let explicit = configured.path().join("manifests");

    let options = DownloadOptions::builder()
        .manifest_cache_dir(&explicit)
        .build();

    // The library entry points must not override an explicit directory.
    assert_eq!(
        options
            .with_configured_manifest_cache_dir()
            .manifest_cache_dir,
        Some(explicit)
    );
}

#[tokio::test]
async fn with_configured_manifest_cache_dir_applies_configuration() {
    use super::DownloadOptions;

    let options = DownloadOptions::default();
    assert_eq!(options.manifest_cache_dir, None);

    // Without an explicit directory the configured cache directory is used.
    assert_eq!(
        options
            .with_configured_manifest_cache_dir()
            .manifest_cache_dir,
        Some(super::configured_manifest_cache_dir())
    );
}

#[tokio::test]
async fn manifest_cache_dir_prefers_cache_manager_over_options() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::traits::FileSystemCacheManager;
    use super::DownloadOptions;

    let configured = tempfile::TempDir::new().unwrap();
    let manager_dir = tempfile::TempDir::new().unwrap();

    let options = DownloadOptions::builder()
        .manifest_cache_dir(configured.path())
        .build();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client).with_cache_manager(
        std::sync::Arc::new(FileSystemCacheManager::new(manager_dir.path())),
    );

    // An injected cache manager still wins.
    assert_eq!(
        downloader.manifest_cache_dir(),
        manager_dir.path().join("manifests")
    );
}

#[tokio::test]
async fn manifest_cache_dir_without_cache_manager() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::DownloadOptions;

    let options = DownloadOptions::default();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client);

    // Without a cache manager, should fall back to default location
    let cache_dir = downloader.manifest_cache_dir();
    let default_dir = super::cache::default_manifest_cache_dir();
    assert_eq!(cache_dir, default_dir);
}

/// A downloader whose options carry no manifest cache directory resolves the
/// configured one, so dry-run previews read manifests from the location the
/// configuration points at.
#[tokio::test]
async fn configured_manifest_cache_dir_falls_back_to_config() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::DownloadOptions;

    let options = DownloadOptions::default();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client);

    assert_eq!(
        downloader.configured_manifest_cache_dir(),
        super::configured_manifest_cache_dir()
    );
}

#[tokio::test]
async fn configured_manifest_cache_dir_keeps_explicit_directory() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::DownloadOptions;

    let configured = tempfile::TempDir::new().unwrap();
    let explicit = configured.path().join("manifests");

    let options = DownloadOptions::builder()
        .manifest_cache_dir(&explicit)
        .build();
    let client = create_http_client();
    let downloader = CommonDownloader::with_client(options, client);

    // An explicit directory wins over the configuration.
    assert_eq!(downloader.configured_manifest_cache_dir(), explicit);
}

#[tokio::test]
async fn configured_manifest_cache_dir_keeps_cache_manager() {
    use super::common::CommonDownloader;
    use super::http::create_http_client;
    use super::traits::FileSystemCacheManager;
    use super::DownloadOptions;

    let manager_dir = tempfile::TempDir::new().unwrap();

    let client = create_http_client();
    let downloader = CommonDownloader::with_client(DownloadOptions::default(), client)
        .with_cache_manager(std::sync::Arc::new(FileSystemCacheManager::new(
            manager_dir.path(),
        )));

    // An injected cache manager still wins over the configuration.
    assert_eq!(
        downloader.configured_manifest_cache_dir(),
        manager_dir.path().join("manifests")
    );
}

#[tokio::test]
async fn download_options_builder_sets_cache_manager() {
    use super::traits::FileSystemCacheManager;
    use super::DownloadOptions;

    let temp_dir = tempfile::TempDir::new().unwrap();
    let cache_mgr = std::sync::Arc::new(FileSystemCacheManager::new(temp_dir.path()));

    let options = DownloadOptions::builder()
        .target_dir("/tmp/test-cm")
        .cache_manager(cache_mgr.clone())
        .build();

    assert!(options.cache_manager.is_some());
    // Verify the cache dir matches
    let cm = options.cache_manager.unwrap();
    assert_eq!(cm.cache_dir(), temp_dir.path());
}

/// Index of the `\r\n\r\n` that terminates an HTTP request head, if one is there.
fn http_head_end(head: &[u8]) -> Option<usize> {
    const TERMINATOR: &[u8] = b"\r\n\r\n";
    head.windows(TERMINATOR.len())
        .position(|window| window == TERMINATOR)
}

/// The request line of a head whose terminator starts at `head_end`: everything
/// before its first CRLF, or the whole prefix when that terminator is the first.
fn request_line(head: &[u8], head_end: usize) -> &[u8] {
    const CRLF: &[u8] = b"\r\n";
    let line_end = head[..head_end]
        .windows(CRLF.len())
        .position(|window| window == CRLF)
        .unwrap_or(head_end);
    &head[..line_end]
}

/// Exact shape check for a request line: `GET /payload` over `HTTP/1.0` or
/// `HTTP/1.1`, three fields and nothing else. This test's client asks for one
/// URL and never sends anything else, so prefix matching would let
/// `/payload.bin` or `HTTP/2` pass as the counted request.
fn is_payload_get(line: &[u8]) -> bool {
    const METHOD: &[u8] = b"GET";
    const TARGET: &[u8] = b"/payload";
    const HTTP_1_0: &[u8] = b"HTTP/1.0";
    const HTTP_1_1: &[u8] = b"HTTP/1.1";
    let mut fields = line.split(|byte| *byte == b' ');
    // Asking for a fourth field is how "exactly three" gets enforced: a trailing
    // space or an extra token after the version leaves something here.
    match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(method), Some(target), Some(version), None) => {
            method == METHOD && target == TARGET && (version == HTTP_1_0 || version == HTTP_1_1)
        }
        _ => false,
    }
}

/// Reads one HTTP request head from an accepted connection and reports whether it
/// carries the exact request line this test counts -- `GET /payload HTTP/1.0` or
/// `HTTP/1.1`, terminated by `\r\n\r\n`. Both halves of the in-test server (the
/// scripted serving loop and the grace window) ask it, which is what makes them agree
/// on what a request is.
///
/// A successful `accept()` only proves the TCP handshake: the peer may connect
/// and never send a byte, or hang up immediately. Counting on that evidence would
/// let a request-less connection inflate the request count, so the count waits for
/// the request itself. Anything short of a complete head with that request line
/// returns false and leaves the counter alone: no data, an early close, an expired
/// read budget, or a request line this server does not recognise.
///
/// The check is narrow on the request line and deliberately shallow on the rest:
/// fields after it are only scanned for the terminator, never parsed. This identifies
/// the one GET this test's own client can send; it is not an HTTP/1.x conformance
/// check, and a head with malformed header fields would still match.
///
/// `deadline` is the connection's read cutoff, taken when the connection was
/// accepted (not when this function happens to start) so the budget measures the
/// connection rather than the reader thread's scheduling. No read is *started*
/// once it has passed: the loop returns first, so a client cannot earn a fresh
/// allowance by dribbling bytes. Only the one read already in flight may finish
/// afterwards, and a head is counted only if it completed within
/// `deadline + OVERSHOOT`.
///
/// Both of those are logical bounds. `SO_RCVTIMEO` says when the OS is *allowed*
/// to report a timeout, not when it must, and `Instant::now()` is sampled after a
/// read returns, so a heavily loaded runner can hand back a byte or a timeout
/// later than either bound. `OVERSHOOT` is the tolerance granted to that delivery
/// delay -- it is not a hard real-time guarantee, and nothing here claims one.
fn reads_payload_get(socket: &mut std::net::TcpStream, deadline: std::time::Instant) -> bool {
    use std::io::{ErrorKind, Read};
    use std::time::Instant;

    // Never arm a zero timeout: `SO_RCVTIMEO` of zero means "wait forever" on
    // Linux (zero timeval) and on Windows (zero DWORD) alike, and sub-millisecond
    // values round down to it, so 1 ms is the shortest timeout armed here.
    const MIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1);
    // How late after `deadline` the read already in flight may land and still have
    // its head counted. Covers delivery of that one read; it never licenses a new
    // one, which is what the loop guard below is for.
    const OVERSHOOT: std::time::Duration = std::time::Duration::from_millis(2);
    // The client's own GET head is a few hundred bytes; anything larger is
    // either not this request or is dribbling bytes to own the window.
    const MAX_HEAD: usize = 16 * 1024;

    let counted_deadline = deadline + OVERSHOOT;

    // A socket accepted from a non-blocking listener inherits non-blocking mode
    // on macOS/BSD but not on Linux or Windows, and a non-blocking socket ignores
    // SO_RCVTIMEO, so block first and only then arm timeouts.
    socket
        .set_nonblocking(false)
        .expect("grace server could not switch the accepted socket to blocking mode");

    let mut head = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            // Budget spent. Returning here is what keeps `OVERSHOOT` a tolerance
            // for the in-flight read instead of a licence to start another one, and
            // it leaves whatever the last read returned as the final answer.
            return false;
        }
        socket
            .set_read_timeout(Some(std::cmp::max(MIN_TIMEOUT, left)))
            .expect("grace server could not arm the socket read timeout");
        match socket.read(&mut chunk) {
            // Closed cleanly before sending anything.
            Ok(0) => return false,
            Ok(read) => {
                head.extend_from_slice(&chunk[..read]);
                if head.len() > MAX_HEAD {
                    return false;
                }
                if let Some(head_end) = http_head_end(&head) {
                    // A head only counts if it landed while the connection still
                    // owned its budget, `OVERSHOOT` of delivery delay aside.
                    return Instant::now() < counted_deadline
                        && is_payload_get(request_line(&head, head_end));
                }
            }
            // An expired SO_RCVTIMEO surfaces as WouldBlock on Linux and macOS
            // and as TimedOut on Windows; either way the peer sent nothing more
            // inside its budget, which is not a request to count.
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return false;
            }
            // A signal-interrupted read can be retried within the same budget.
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            // The client hanging up mid-request is a connection without a
            // countable request, not a server fault.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                        | ErrorKind::NotConnected,
                ) =>
            {
                return false;
            }
            Err(error) => panic!("grace server read failed: {error}"),
        }
    }
}

/// A request beyond the scripted pair is a bug, not a refused connection: answer
/// it with an error status so the count sees it and the good body is never served
/// twice.
const REFUSED: &str =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// The refetch test's scripted serving loop: hand out `bodies` in order, one per
/// connection that delivered a complete request head carrying the exact expected
/// request line -- `GET /payload HTTP/1.0` or `HTTP/1.1`.
///
/// This is the same evidence the grace window uses, so both halves of the in-test
/// server count requests rather than connections or bytes. A connection that sends
/// nothing, closes early, stops short of the head terminator, or asks for something
/// else is ignored: it does not raise `counter`, does not advance `served`, does not
/// consume a scripted body, and gets no response. `bodies[served]` is only read after
/// a recognised head, so an unrecognised connection cannot shift the responses the
/// real requests receive.
///
/// Two time bounds, each checked at one granularity. The stage deadline
/// (`first_request`, then `between_requests` after a served response) is asserted on
/// every pass of the loop, so a stream of request-less connections cannot postpone it,
/// and it only restarts once a response was served -- ignoring a connection never buys
/// more time. Each accepted connection then gets a read cutoff of
/// `min(read_cap, what is left of that deadline)` measured from a single clock sample
/// at accept; `reads_payload_get` spends it on the connection rather than on each read,
/// and starts no read once it is gone. Both bounds are logical -- see
/// `reads_payload_get` for what a socket timeout can and cannot promise.
///
/// The request-line check is a shape match, not HTTP/1.x conformance: no header field
/// syntax is parsed. Its job is to recognise the single GET this test's own client can
/// make, not to validate the protocol.
///
/// Panics with the observed count if the stage deadline expires before every body
/// was served, which is the failure the refetch test exists to report.
fn serve_scripted_bodies(
    listener: &std::net::TcpListener,
    counter: &std::sync::atomic::AtomicUsize,
    bodies: &[&str],
    first_request: std::time::Duration,
    between_requests: std::time::Duration,
    read_cap: std::time::Duration,
) {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let mut deadline = Instant::now() + first_request;
    let mut served = 0usize;
    while served < bodies.len() {
        // The stage deadline is checked on every pass, not only when `accept` comes
        // up empty: a connection stream that carries no request must not be able to
        // keep this timeout from ever being evaluated.
        assert!(
            Instant::now() < deadline,
            "expected {} requests, got {} before the deadline",
            bodies.len(),
            served
        );
        match listener.accept() {
            Ok((mut socket, _)) => {
                // One sample, so the connection's cutoff is `min(read_cap, left)` from
                // the moment it was accepted and cannot drift past the stage deadline
                // by the width of a second reading of the clock. The separate
                // `OVERSHOOT` inside `reads_payload_get` is still only a delivery
                // tolerance for the read already in flight.
                let accepted_at = Instant::now();
                let left = deadline.saturating_duration_since(accepted_at);
                let budget_end = accepted_at + std::cmp::min(read_cap, left);
                if reads_payload_get(&mut socket, budget_end) {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let body = bodies[served];
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                    served += 1;
                    deadline = Instant::now() + between_requests;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("retry server accept failed: {error}"),
        }
    }
}

/// The refetch test's grace window: keep accepting until `accept_window` elapses
/// and count only the connections whose complete request head carries the exact
/// expected request line (`GET /payload HTTP/1.0` or `HTTP/1.1`), answering those
/// with [`REFUSED`].
///
/// Split out of the test body so the counting rule can be driven directly with raw
/// connections; the target test's own success path never reaches this branch, so
/// that test passing says nothing about it on its own.
///
/// The window decides only which connections are *accepted*. Each accepted
/// connection gets its own reader thread, and its `read_budget` starts at the
/// moment of `accept` -- the deadline is computed here and handed over, so thread
/// scheduling cannot lengthen a connection that was supposed to be running out. A
/// client that stalls can therefore neither consume the whole window nor stop the
/// listener from accepting the connections queued behind it. Every reader is joined
/// before this returns, which is what makes the counter final for the assertion.
fn count_extra_requests(
    listener: &std::net::TcpListener,
    counter: Arc<std::sync::atomic::AtomicUsize>,
    accept_window: std::time::Duration,
    read_budget: std::time::Duration,
) {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let grace_deadline = Instant::now() + accept_window;
    let mut readers = Vec::new();
    while Instant::now() < grace_deadline {
        match listener.accept() {
            Ok((mut socket, _)) => {
                let counter = counter.clone();
                let budget_end = Instant::now() + read_budget;
                readers.push(std::thread::spawn(move || {
                    // A finished handshake is not a request: only a complete,
                    // recognised `GET /payload` counts, and only then is the refusal
                    // written. A connection that stalls, sends a partial head, or
                    // closes immediately is dropped uncounted.
                    if reads_payload_get(&mut socket, budget_end) {
                        counter.fetch_add(1, Ordering::SeqCst);
                        // Best effort: the count already recorded the extra request,
                        // this short reply cannot fill a socket buffer, and the
                        // client may already be gone.
                        let _ = socket.write_all(REFUSED.as_bytes());
                    }
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("retry server accept failed: {error}"),
        }
    }
    // Joining is not ceremony: an increment that landed after the refetch test
    // read the counter would turn a correct run into a reported failure.
    for reader in readers {
        reader.join().unwrap();
    }
}

#[tokio::test]
async fn a_corrupted_first_transfer_is_refetched_and_succeeds() {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let writer = LogWriter(log.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/payload", listener.local_addr().unwrap());
    let good = b"correct";
    // The request count is the behavioural assertion: one initial request plus
    // exactly one refetch after the corrupted body is rejected. The log text is
    // asserted unconditionally below, because `buffer_unordered` polls its
    // futures on the task driving them, so the scoped subscriber sees every
    // event the downloader emits (a spawned task would not, and the download
    // path spawns none).
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_for_worker = requests.clone();
    let worker = std::thread::spawn(move || {
        // First response carries a body whose digest cannot match; the retry
        // must issue a fresh request instead of reusing those bytes.
        let bodies = ["corrupted in flight", "correct"];
        // Non-blocking accept with a deadline: if the downloader never refetches,
        // fail with the observed request count instead of blocking forever in
        // `join`. Progress deadlines rather than one fixed budget -- 30 s to reach
        // the first request (tempdir, index DB, download lock), then 15 s after
        // each served response, which still dwarfs the production 1 s backoff --
        // and a 10 s cap per connection, the value this loop read with before.
        listener.set_nonblocking(true).unwrap();
        serve_scripted_bodies(
            &listener,
            &requests_for_worker,
            &bodies,
            Duration::from_secs(30),
            Duration::from_secs(15),
            Duration::from_secs(10),
        );
        // Grace window: keep accepting for a moment after the second response.
        // Without it a third request would vanish into a refused connection and
        // the count below could not observe it. The window gates accepts only; each
        // accepted connection is read on its own thread with a 200 ms budget, which
        // is far longer than a loopback GET needs to arrive and too short for one
        // stalled client to spend the whole window.
        count_extra_requests(
            &listener,
            requests_for_worker,
            Duration::from_secs(2),
            Duration::from_millis(200),
        );
    });
    let root = tempfile::tempdir().unwrap();
    let package = payload_package(url, good);
    // Scope the subscriber to each poll without changing the global default.
    let result = fixture_downloader(true)
        .download_packages(std::slice::from_ref(&package), root.path(), "fixture")
        .with_subscriber(subscriber)
        .await;
    // Bounded by the server's own deadlines, so a downloader that stops
    // refetching fails with the server-side message instead of hanging here.
    worker.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        std::fs::read(root.path().join("fixture.vsix")).unwrap(),
        good
    );
    // Joining first is what makes the count readable: the server thread, and with
    // it the grace window's per-connection readers -- which it joins before
    // returning -- are finished, so every increment has landed. Fewer than two
    // means the corrupted body was reused; more means redundant HTTP requests, each
    // one counted only after the grace window had read its complete request head and
    // answered it with an error status.
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "the corrupted body must be refetched exactly once"
    );
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let expected_warning = format!(
        "Hash mismatch for fixture.vsix (attempt 1/{}), refetching: expected {}, got {}",
        download_total_attempts(),
        super::hash::compute_hash(good),
        super::hash::compute_hash(b"corrupted in flight")
    );
    assert!(
        log.contains(&expected_warning),
        "the refetch warning must be captured: {log}"
    );
}

/// The scripted serving loop and the grace window now agree on what a request is,
/// so a connection that asks for something else is ignored: not counted, not
/// answered, and -- the point -- it does not consume a scripted body, leaving the
/// requests that follow with the responses they were promised.
///
/// Synchronisation is by bytes rather than by the clock: the server closes a
/// connection as soon as it has judged it, so seeing EOF on the unrecognised client
/// proves the loop already moved past it. Every read here is bounded by a socket
/// timeout, so a server that stops judging connections fails the test instead of
/// hanging it.
#[test]
fn main_serving_loop_ignores_connections_that_ask_for_nothing() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    // The mode the refetch test puts the listener in.
    listener.set_nonblocking(true).unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    // A channel rather than `join`: this loop is supposed to finish, and a version of
    // it that never does has to fail the test instead of hanging the suite.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let server_counter = counter.clone();
    std::thread::spawn(move || {
        serve_scripted_bodies(
            &listener,
            &server_counter,
            &["corrupted in flight", "correct"],
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_millis(300),
        );
        let _ = done_tx.send(());
    });

    // 1. A well-formed head for the wrong resource. Reading it to EOF is what times
    //    the next step, and the empty result is the proof it was served nothing.
    let mut wrong = std::net::TcpStream::connect(address).unwrap();
    wrong
        .write_all(b"GET /wrong HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    wrong
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut refused = String::new();
    wrong
        .read_to_string(&mut refused)
        .expect("the server never judged the connection");
    assert!(
        refused.is_empty(),
        "an unrecognised request must not be served: {refused:?}"
    );

    // 2. The first real request has to get the FIRST scripted body, which is only
    //    true if the ignored connection left `served` where it was.
    let mut first = std::net::TcpStream::connect(address).unwrap();
    first
        .write_all(b"GET /payload HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut got = String::new();
    first.read_to_string(&mut got).unwrap();
    assert!(got.ends_with("corrupted in flight"), "{got:?}");

    // 3. The second real request gets the second body. `HTTP/1.0` here as well, so
    //    the loop is shown to accept both versions it claims to.
    let mut second = std::net::TcpStream::connect(address).unwrap();
    second
        .write_all(b"GET /payload HTTP/1.0\r\nhost: x\r\n\r\n")
        .unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut got = String::new();
    second.read_to_string(&mut got).unwrap();
    assert!(got.ends_with("correct"), "{got:?}");

    // The loop reporting in is what makes the count final before it is read. The bound
    // is above the sum of the client-side read timeouts, so a loop that stops making
    // progress fails here rather than hanging the suite.
    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the serving loop never finished, so its waits are unbounded");
    assert_eq!(
        counter.load(Ordering::SeqCst),
        2,
        "three connections arrived, two of them requests"
    );
}

/// The serving loop reports its stage deadline *at* the deadline, not after whatever
/// the connections queued in front of it happen to cost. Fifteen silent connections
/// wait in the accept queue before the loop starts, against a 300 ms stage and a
/// 100 ms per-connection read cap, so the stage has to be declared lost at about
/// 300 ms with the queue still untouched. A loop that armed a fixed 10 s socket
/// timeout per connection and consulted the deadline only when `accept` came up empty
/// sat in the first connection for 10 s instead -- measured, not assumed.
#[test]
fn main_serving_loop_deadline_is_not_starved_by_connections() {
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let stage = Duration::from_millis(300);
    let read_cap = Duration::from_millis(100);
    // Fifteen silent connections need about 1.5 s of loop time, five times the stage.
    let queued = 15usize;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let counter = Arc::new(AtomicUsize::new(0));

    // Handshake first, send nothing, and hold the sockets open until the loop is done:
    // they are all in the accept queue before the server takes its first look.
    let silent: Vec<TcpStream> = (0..queued)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();

    let server_counter = counter.clone();
    // `catch_unwind` into a channel: the loop is expected to end by tripping its own
    // stage assertion, and either ending has to reach this thread, so a loop that blocks
    // on a connection fails the bounded `recv` below instead of hanging the suite.
    //
    // Both ends of the measurement are taken inside the worker. Sampling the start in
    // the parent after `spawn` lets a worker that ran first spend the whole stage before
    // the parent resumes; sampling the end in the parent after `recv_timeout` folds the
    // parent's own wake-up delay into the result. Either way `waited` would describe the
    // parent's scheduling rather than the loop's, and fail a loop that behaved correctly.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            serve_scripted_bodies(
                &listener,
                &server_counter,
                &["never served"],
                stage,
                stage,
                read_cap,
            );
        }));
        let waited = started.elapsed();
        let _ = done_tx.send((waited, outcome));
    });

    let (waited, outcome) = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the serving loop never finished, so its waits are unbounded");
    drop(silent);

    // "It panicked" is not the expected outcome -- why it panicked is. A failed
    // `set_read_timeout`, an accept error, or an assertion elsewhere in these helpers
    // unwinds just the same, and treating any of them as the deadline would let this
    // test pass for reasons that have nothing to do with what it claims to check.
    let panic_message = match outcome {
        Ok(()) => {
            panic!("the serving loop finished without tripping its stage deadline: {waited:?}")
        }
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_string())
            })
            .unwrap_or_else(|| "panic with a non-string payload".to_string()),
    };
    assert!(
        panic_message.contains("expected 1 requests, got 0 before the deadline"),
        "unexpected panic instead of the stage deadline: {panic_message}"
    );
    // The abort is expected at `stage + read_cap` (~400 ms). The bound is deliberately
    // loose in both directions: a saturated runner can delay a correct pass by
    // hundreds of ms, while the shape this guards against -- a fixed 10 s socket
    // timeout per connection -- is an order of magnitude away. With the per-connection
    // read cutoff already in place, a queue drained past the deadline reaches
    // `WouldBlock` in the same millisecond, so the check's position in the loop is not
    // separately observable here; what this pins is how long one connection may block.
    assert!(
        waited >= stage && waited < Duration::from_secs(3),
        "the queued connections postponed the deadline check: {waited:?}"
    );
    assert_eq!(
        counter.load(Ordering::SeqCst),
        0,
        "connections without the expected request line must not count"
    );
}

/// The counted request is matched exactly, not by prefix: `/payload.bin` and
/// `HTTP/2` are not the request this test claims to have seen.
#[test]
fn grace_window_request_lines_are_matched_exactly() {
    assert!(is_payload_get(b"GET /payload HTTP/1.1"));
    assert!(is_payload_get(b"GET /payload HTTP/1.0"));
    // Same prefix, different resource.
    assert!(!is_payload_get(b"GET /payload.bin HTTP/1.1"));
    assert!(!is_payload_get(b"GET /payloads HTTP/1.1"));
    assert!(!is_payload_get(b"GET /payload?x=1 HTTP/1.1"));
    assert!(!is_payload_get(b"GET / HTTP/1.1"));
    // Same prefix, different version.
    assert!(!is_payload_get(b"GET /payload HTTP/2"));
    assert!(!is_payload_get(b"GET /payload HTTP/1.2"));
    assert!(!is_payload_get(b"GET /payload HTTP/1"));
    // Exactly three fields: a fourth token or a trailing space is a different
    // request line, not a tolerated one.
    assert!(!is_payload_get(b"GET /payload HTTP/1.1 extra"));
    assert!(!is_payload_get(b"GET /payload HTTP/1.1 "));
    assert!(!is_payload_get(b"GET  /payload HTTP/1.1"));
    assert!(!is_payload_get(b"GET /payload"));
    assert!(!is_payload_get(b""));
    // Other methods, including a lowercase spelling this server does not accept.
    assert!(!is_payload_get(b"POST /payload HTTP/1.1"));
    assert!(!is_payload_get(b"HEAD /payload HTTP/1.1"));
    assert!(!is_payload_get(b"get /payload HTTP/1.1"));

    // A head has to be terminated before its request line is considered at all,
    // and the request line stops at the first CRLF even with headers following.
    let with_headers = b"GET /payload HTTP/1.1\r\nhost: x\r\naccept: */*\r\n\r\n";
    let head_end = http_head_end(with_headers).expect("terminated head");
    assert_eq!(
        request_line(with_headers, head_end),
        b"GET /payload HTTP/1.1"
    );
    assert!(is_payload_get(request_line(with_headers, head_end)));
    assert!(http_head_end(b"GET /payload HTTP/1.1\r\nhost: x\r\n").is_none());
    let bare = b"GET /payload HTTP/1.1\r\n\r\n";
    let head_end = http_head_end(bare).expect("bare head");
    assert_eq!(request_line(bare, head_end), b"GET /payload HTTP/1.1");
    let wrong = b"GET /payload.bin HTTP/1.1\r\n\r\n";
    let head_end = http_head_end(wrong).expect("terminated wrong request");
    assert!(!is_payload_get(request_line(wrong, head_end)));
}

/// `reads_payload_get` detects requests, not connections: every shape of
/// "connected, but no request" is false, and only a complete head carrying the exact
/// expected request line is true.
#[test]
fn grace_window_reads_ignore_connections_without_a_request() {
    use std::io::Write;
    use std::time::{Duration, Instant};

    let budget = Duration::from_millis(150);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accept = || listener.accept().unwrap().0;
    // A fresh cutoff per connection, the way the grace window hands one over at
    // accept.
    let reads =
        |socket: &mut std::net::TcpStream| reads_payload_get(socket, Instant::now() + budget);

    // 1. Handshake only, and the client stays connected: the reader must give up on its
    //    budget instead of waiting for a request that never arrives. The wait is
    //    measured inside the reader and reported through a bounded channel -- a
    //    stopwatch upper bound written in the parent cannot survive a saturated runner
    //    (it cost 2 of 10 runs on 16 busy loops), while no bound at all would let an
    //    un-armed timeout park the suite.
    let silent = std::net::TcpStream::connect(address).unwrap();
    let mut socket = accept();
    let (waited_tx, waited_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let counted = reads_payload_get(&mut socket, started + budget);
        let _ = waited_tx.send((counted, started.elapsed()));
    });
    let (counted, waited) = waited_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a silent connection parked the reader instead of giving up on its budget");
    assert!(!counted, "a silent connection must not be a request");
    assert!(
        waited >= budget,
        "the reader returned before spending its budget: {waited:?} of {budget:?}"
    );

    // 2. Connected and closed before sending: a clean EOF is not a request.
    drop(silent);
    drop(std::net::TcpStream::connect(address).unwrap());
    let mut socket = accept();
    assert!(!reads(&mut socket));

    // 3. Bytes, but no terminator: an unfinished head is not a request.
    let mut partial = std::net::TcpStream::connect(address).unwrap();
    partial
        .write_all(b"GET /payload HTTP/1.1\r\nhost: x\r\n")
        .unwrap();
    let mut socket = accept();
    assert!(!reads(&mut socket));

    // 4. A terminated head that is not this request.
    let mut wrong = std::net::TcpStream::connect(address).unwrap();
    wrong
        .write_all(b"GET /payload.bin HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    let mut socket = accept();
    assert!(!reads(&mut socket));

    // 5. The request this test counts.
    let mut client = std::net::TcpStream::connect(address).unwrap();
    client
        .write_all(b"GET /payload HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    let mut socket = accept();
    assert!(reads(&mut socket));

    // 6. A head larger than one read's buffer: the pieces accumulate against the one
    //    cutoff for the connection and are recognised as a whole. `reads` returning true
    //    is the assertion. How the budget is spent across reads belongs to the dribble
    //    test, so there is no wall-clock bound here -- a parent preempted right after the
    //    reader returns would fail one for nothing.
    let mut chunked = std::net::TcpStream::connect(address).unwrap();
    let head = format!(
        "GET /payload HTTP/1.1\r\nhost: x\r\nx-padding: {}\r\n\r\n",
        "a".repeat(1024)
    );
    chunked.write_all(head.as_bytes()).unwrap();
    let mut socket = accept();
    assert!(reads(&mut socket));
}

/// A connection's read budget belongs to the connection, not to each read: a
/// client dribbling a head across the budget is left uncounted at the budget,
/// rather than collecting a fresh allowance for every read.
#[test]
fn grace_window_read_budget_belongs_to_the_connection() {
    use std::io::Write;
    use std::time::{Duration, Instant};

    let budget = Duration::from_millis(150);
    // Pieces 100 ms apart on a 150 ms budget is the shape that separates the two
    // models: every individual gap fits in one read's timeout, so a reader that
    // re-armed the full budget per read would still be waiting when the terminator
    // lands and would count this head. The sleeps belong to the slow client under
    // test, not to the measured path -- the reader returns at its own budget.
    let gap = Duration::from_millis(100);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    // The dribble is anchored to the reader's clock by a token sent right after the
    // cutoff is computed. Started on spawn instead, a parent descheduled between
    // `spawn` and `Instant::now()` could find all three pieces already buffered when
    // the reader begins, and a head that is supposed to arrive too late would look
    // complete for purely scheduling reasons.
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if go_rx.recv().is_err() {
            return;
        }
        let pieces: [&[u8]; 3] = [b"GET /pay", b"load HTTP/1.1\r\n", b"\r\n"];
        for piece in pieces {
            // The reader leaves at its budget, so the later writes fail; that
            // failure belongs to the client, not to this test.
            if client.write_all(piece).is_err() {
                return;
            }
            std::thread::sleep(gap);
        }
    });

    let (mut socket, _) = listener.accept().unwrap();
    let started = Instant::now();
    go_tx
        .send(())
        .expect("the dribbling client thread is already gone");
    let counted = reads_payload_get(&mut socket, started + budget);
    let waited = started.elapsed();
    assert!(
        !counted,
        "a head arriving after the budget is not a request"
    );
    assert!(
        waited >= budget && waited < Duration::from_secs(3),
        "the connection waited {waited:?} on a {budget:?} budget"
    );
}

/// The cutoff closes *reads*, not just the window: with the connection's budget
/// gone the reader returns without starting another read, and a head that would
/// only have completed after it is left uncounted -- and unread.
#[test]
fn grace_window_starts_no_read_after_its_budget() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    let head = b"GET /payload HTTP/1.1\r\nhost: x\r\n\r\n";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    // 1. A whole request sitting in the buffer against a budget that is already
    //    spent. The bytes being *still there* afterwards is the observation that no
    //    read started at all -- a stopwatch cannot tell a read that consumed nothing
    //    from no read.
    let mut early = std::net::TcpStream::connect(address).unwrap();
    early.write_all(head).unwrap();
    let mut socket = listener.accept().unwrap().0;
    let spent = Instant::now();
    std::thread::sleep(Duration::from_millis(5)); // puts `spent` unambiguously past
    let started = Instant::now();
    assert!(!reads_payload_get(&mut socket, spent));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "an expired budget did not return at once: {:?}",
        started.elapsed()
    );
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut leftover = [0u8; 64];
    let seen = socket.read(&mut leftover).unwrap();
    assert_eq!(&leftover[..seen], &head[..], "a read ran after the budget");

    // 2. The read that is allowed to finish: the head is already on the wire when
    //    the reader starts, so it lands well inside the cutoff and counts.
    let mut quick = std::net::TcpStream::connect(address).unwrap();
    quick.write_all(head).unwrap();
    let mut socket = listener.accept().unwrap().0;
    assert!(reads_payload_get(
        &mut socket,
        Instant::now() + Duration::from_millis(150)
    ));

    // 3. A terminator that only arrives after the cutoff: the partial head is the
    //    reader's final answer, no second read starts, and the terminator is still
    //    on the socket to prove it stopped there.
    let mut dribble = std::net::TcpStream::connect(address).unwrap();
    dribble
        .write_all(b"GET /payload HTTP/1.1\r\nhost: x\r\n")
        .unwrap();
    // The late terminator is scheduled from the reader's clock, not from `spawn`: a
    // parent descheduled between the two would push the cutoff past a terminator that
    // had already landed, and a head this test must reject would look complete.
    let (late_tx, late_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if late_rx.recv().is_err() {
            return;
        }
        // Ten times the cutoff below, so that only a reader which genuinely started
        // a new read -- not one the scheduler happened to delay -- could consume this.
        std::thread::sleep(Duration::from_millis(400));
        let _ = dribble.write_all(b"\r\n");
    });
    let mut socket = listener.accept().unwrap().0;
    let started = Instant::now();
    late_tx
        .send(())
        .expect("the late-terminator thread is already gone");
    assert!(
        !reads_payload_get(&mut socket, started + Duration::from_millis(40)),
        "a head completed after the cutoff must not count"
    );
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut remainder = [0u8; 16];
    let seen = socket.read(&mut remainder).unwrap();
    assert_eq!(
        &remainder[..seen],
        b"\r\n",
        "the reader started another read and consumed the late terminator"
    );
}

/// What the refetch test's `requests == 2` depends on: inside the grace window a
/// connection raises the counter only when its complete head carries the exact
/// expected request line, and only that connection is answered. Eight connections,
/// one request, with four stalled ones queued ahead of it.
#[test]
fn grace_window_counts_only_request_heads() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    // Exactly the mode the refetch test leaves the listener in.
    listener.set_nonblocking(true).unwrap();

    // Every client is connected -- and has sent whatever it sends -- before the
    // window opens, so the accept queue fixes the order and no sleeps are needed.
    // Four of them stall for a whole read budget each, and the real request is
    // queued last behind them.
    let silent = std::net::TcpStream::connect(address).unwrap();
    let mut partial_a = std::net::TcpStream::connect(address).unwrap();
    partial_a
        .write_all(b"GET /payload HTTP/1.1\r\nhost: a\r\n")
        .unwrap();
    let mut partial_b = std::net::TcpStream::connect(address).unwrap();
    partial_b
        .write_all(b"GET /payload HTTP/1.1\r\nhost: b\r\n")
        .unwrap();
    let mut partial_c = std::net::TcpStream::connect(address).unwrap();
    partial_c
        .write_all(b"GET /payload HTTP/1.1\r\nhost: c\r\n")
        .unwrap();
    drop(std::net::TcpStream::connect(address).unwrap());
    let mut prefix = std::net::TcpStream::connect(address).unwrap();
    prefix
        .write_all(b"GET /payload.bin HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    let mut version = std::net::TcpStream::connect(address).unwrap();
    version
        .write_all(b"GET /payload HTTP/2\r\nhost: x\r\n\r\n")
        .unwrap();
    let mut client = std::net::TcpStream::connect(address).unwrap();
    client
        .write_all(b"GET /payload HTTP/1.1\r\nhost: x\r\naccept: */*\r\n\r\n")
        .unwrap();

    let counter = Arc::new(AtomicUsize::new(0));
    // Four stalled connections need 1.6 s if they were read in turn, so a loop that
    // let them block the listener would never reach the real request inside this
    // window. Reading each on its own thread is what makes the last one count. The
    // scales are deliberately wide: the window has to leave the accept loop room to
    // reach all eight connections even after a few scheduler slices, which a
    // 250 ms/150 ms version of this test did not, and got wrong on a saturated
    // Windows runner.
    count_extra_requests(
        &listener,
        counter.clone(),
        Duration::from_millis(1200),
        Duration::from_millis(400),
    );
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "eight connections arrived, one of them a request"
    );

    // The counted request was answered; the request-less ones were not answered
    // at all, which is what keeps the count and the refusal describing the same
    // event.
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert!(answer.contains("500 Internal Server Error"), "{answer:?}");
    for mut noise in [silent, partial_a, partial_b, partial_c, prefix, version] {
        let mut reply = String::new();
        let _ = noise.read_to_string(&mut reply);
        assert!(
            reply.is_empty(),
            "an uncounted connection was answered: {reply:?}"
        );
    }
}

#[tokio::test]
async fn exhausted_retries_name_the_package_and_the_reason() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/Microsoft.VC.MFC.vsix")
        .with_body("persistently corrupted")
        .expect(download_total_attempts())
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let mut package = payload_package(
        format!("{}/Microsoft.VC.MFC.vsix", server.url()),
        b"the real bytes",
    );
    package.payloads[0].file_name = "Microsoft.VC.MFC.vsix".into();
    let result = fixture_downloader(true)
        .download_packages(&[package], root.path(), "MSVC")
        .await;

    let error = result.unwrap_err().to_string();
    // The failing package and its root cause are both visible; a missing
    // bundle artifact is never the only clue.
    assert!(error.contains("Microsoft.VC.MFC.vsix"), "{error}");
    assert!(
        error.contains("did not match its expected SHA256"),
        "{error}"
    );
    assert!(error.contains("MSVC payload download failed"), "{error}");
    assert!(!root.path().join("Microsoft.VC.MFC.vsix").exists());
    mock.assert_async().await;
}

#[tokio::test]
async fn http_failure_reports_payload_context_and_preserves_cached_bytes() {
    use std::sync::Mutex;

    #[derive(Default)]
    struct ErrorProgress(Mutex<Vec<String>>);

    impl super::progress::ProgressHandler for ErrorProgress {
        fn on_start(&self, _: &str, _: usize, _: u64) {}
        fn on_file_start(&self, _: &str, _: u64) {}
        fn on_progress(&self, _: u64) {}
        fn on_file_complete(&self, _: &str, _: &str) {}
        fn on_complete(&self, _: usize, _: usize) {}

        fn on_error(&self, error: &str) {
            self.0.lock().unwrap().push(error.to_owned());
        }
    }

    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/Microsoft.VC.MFC.vsix")
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let root = tempfile::tempdir().unwrap();
    let url = format!("{}/Microsoft.VC.MFC.vsix", server.url());
    let mut package = payload_package(url.clone(), b"the real bytes");
    package.payloads[0].file_name = "Microsoft.VC.MFC.vsix".into();
    let path = root.path().join("Microsoft.VC.MFC.vsix");
    std::fs::write(&path, b"old cached bytes").unwrap();
    let progress = Arc::new(ErrorProgress::default());

    let error = fixture_downloader(true)
        .with_progress_handler(progress.clone())
        .download_packages(&[package], root.path(), "MSVC")
        .await
        .unwrap_err()
        .to_string();

    assert!(
        error.contains(
            "MSVC payload download failed: Microsoft.VC.MFC.vsix could not be transferred"
        ),
        "{error}"
    );
    assert!(error.contains("Cause: Download failed for"), "{error}");
    assert!(error.contains("404 Not Found"), "{error}");
    assert!(error.contains(&url), "{error}");
    assert_eq!(*progress.0.lock().unwrap(), vec![error]);
    assert_eq!(std::fs::read(path).unwrap(), b"old cached bytes");
    mock.assert_async().await;
}
