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

/// Shape check for a request line: `GET /payload HTTP/1.x`, which is all this
/// test's own client can send to its loopback server.
fn is_payload_get(line: &[u8]) -> bool {
    const METHOD: &[u8] = b"GET";
    const TARGET: &[u8] = b"/payload";
    const VERSION: &[u8] = b"HTTP/1.";
    let mut fields = line.split(|byte| *byte == b' ');
    match (fields.next(), fields.next(), fields.next()) {
        (Some(method), Some(target), Some(version)) => {
            method == METHOD && target.starts_with(TARGET) && version.starts_with(VERSION)
        }
        _ => false,
    }
}

/// Reads one HTTP request head from a grace-window connection and reports
/// whether it was the extra `GET /payload` this test counts.
///
/// A successful `accept()` only proves the TCP handshake: the peer may connect
/// and never send a byte, or hang up immediately. Counting on that evidence
/// would let a request-less connection inflate the request count, so the count
/// waits for the request itself. Anything short of a complete, recognised
/// request head returns false and leaves the counter alone: no data, an early
/// close, an expired read budget, or a head this server does not parse.
///
/// `budget` caps a single read and `deadline` caps the connection, so a client
/// that connects and stays silent cannot park the server thread. No read is ever
/// armed with a zero timeout, which on Linux would mean "block forever".
fn reads_payload_get(
    socket: &mut std::net::TcpStream,
    budget: std::time::Duration,
    deadline: std::time::Instant,
) -> bool {
    use std::io::{ErrorKind, Read};
    use std::time::Instant;

    // A head is only worth waiting for while the grace window still has real
    // time in it, and sub-millisecond values round down to the zero timeout this
    // function must never request.
    let min_read = std::time::Duration::from_millis(20);
    // The client's own GET head is a few hundred bytes; anything larger is
    // either not this request or is dribbling bytes to own the window.
    const MAX_HEAD: usize = 16 * 1024;

    // A socket accepted from a non-blocking listener inherits non-blocking mode
    // on macOS/BSD but not on Linux or Windows, and a non-blocking socket ignores
    // SO_RCVTIMEO, so block first and only then arm timeouts.
    socket
        .set_nonblocking(false)
        .expect("grace server could not switch the accepted socket to blocking mode");

    let mut head = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Recorded boundary, not an oversight: with less than `min_read` left in
        // the window this connection is dropped uncounted instead of being given
        // a token read, because the window must not outlive its own deadline and
        // a timeout under a millisecond rounds down to the zero that means "block
        // forever" on Linux. Only a request landing in the last 20 ms of the
        // window can slip through this, and the window itself still ends on time.
        if remaining < min_read {
            return false;
        }
        socket
            .set_read_timeout(Some(std::cmp::min(budget, remaining)))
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
                    return is_payload_get(request_line(&head, head_end));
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

#[tokio::test]
async fn a_corrupted_first_transfer_is_refetched_and_succeeds() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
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
    // A request beyond the scripted pair is a bug, not a refused connection:
    // answer it with an error status so the count sees it and the good body is
    // never served twice.
    const REFUSED: &str =
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let worker = std::thread::spawn(move || {
        // First response carries a body whose digest cannot match; the retry
        // must issue a fresh request instead of reusing those bytes.
        let bodies = ["corrupted in flight", "correct"];
        // Progress deadline rather than one fixed budget: 30 s to reach the
        // first request (tempdir, index DB, download lock), then 15 s after
        // each served response, which still dwarfs the production 1 s backoff.
        let first_request = Duration::from_secs(30);
        let between_requests = Duration::from_secs(15);
        let mut deadline = Instant::now() + first_request;
        // Non-blocking accept with a deadline: if the downloader never
        // refetches, fail with the observed request count instead of blocking
        // forever in `join`.
        listener.set_nonblocking(true).unwrap();
        let mut served = 0usize;
        while served < bodies.len() {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    // A non-blocking listener can yield non-blocking sockets on
                    // some platforms; the HTTP exchange below must block.
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut request = [0u8; 4096];
                    let received = socket.read(&mut request).unwrap();
                    assert!(received > 0, "Retry server received an empty HTTP request");
                    requests_for_worker.fetch_add(1, Ordering::SeqCst);
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        bodies[served].len(),
                        bodies[served]
                    )
                    .unwrap();
                    served += 1;
                    deadline = Instant::now() + between_requests;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "expected {} requests, got {} before the deadline",
                        bodies.len(),
                        served
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("retry server accept failed: {error}"),
            }
        }
        // Grace window: keep accepting for a moment after the second response.
        // Without it a third request would vanish into a refused connection and
        // the count below could not observe it.
        let grace_deadline = Instant::now() + Duration::from_secs(2);
        // Per-read cap inside the window: far longer than a loopback GET needs to
        // arrive, short enough that one stalled connection cannot own the window.
        let grace_read_budget = Duration::from_millis(200);
        while Instant::now() < grace_deadline {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    // A finished handshake is not a request: only a complete,
                    // recognised `GET /payload` counts, and the refusal goes out
                    // only after that. A connection that stalls, sends a partial
                    // head, or closes immediately is dropped uncounted, so it
                    // cannot lift the count above the scripted pair on its own.
                    if reads_payload_get(&mut socket, grace_read_budget, grace_deadline) {
                        requests_for_worker.fetch_add(1, Ordering::SeqCst);
                        // Best effort: the count already recorded the extra
                        // request, this short reply cannot fill a socket buffer,
                        // and the client may already be gone.
                        let _ = socket.write_all(REFUSED.as_bytes());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("retry server accept failed: {error}"),
            }
        }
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
    // Joining first is what makes the count readable: the server thread, and
    // with it every increment, is finished. Fewer than two means the corrupted
    // body was reused; more means redundant HTTP requests, each one counted only
    // after the grace window had read its complete request head and answered it
    // with an error status.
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
