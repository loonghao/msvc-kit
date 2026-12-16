//! End-to-end CLI tests for `msvc-kit cache gc` default dry-run behavior.
//! The blob store resolves to `<install_dir>/cache` (parent of the manifest
//! cache), so the isolated `install_dir` keeps every runtime artifact inside
//! the throw-away directory.
//!
//! Regression for the audit finding: the plan requires GC to be dry-run by
//! default, deleting only with an explicit `--apply`. The binary is executed
//! against a throw-away configuration so the user's real cache cannot be
//! touched; each case checks the blob store state before and after.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate the msvc-kit test binary (cargo >= 1.100 uses build/<hash>/out).
fn get_binary_path() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "msvc-kit.exe"
    } else {
        "msvc-kit"
    };
    let exe_dir = std::env::current_exe()
        .expect("current exe")
        .parent()
        .expect("parent")
        .to_path_buf();

    let mut dir = exe_dir.clone();
    for _ in 0..6 {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return candidate;
        }
        if !dir.pop() {
            break;
        }
    }
    exe_dir.join(exe_name)
}

/// Run the CLI with an isolated config: `install_dir` inside `base`, so the
/// blob store resolves to `<base>/` (parent of `<base>/cache/manifests`).
/// Write a complete valid config so toml deserialization does not require
/// every field at runtime (MsvcKitConfig has no serde defaults).
fn write_isolated_config(config_path: &Path, base: &Path) {
    std::fs::write(
        config_path,
        format!(
            "install_dir = '{}'
cache_dir = '{}'
default_arch = 'x64'
verify_hashes = true
parallel_downloads = 4
",
            base.display(),
            base.join("cache").display()
        ),
    )
    .expect("write isolated config");
}

fn run_cache_gc(base: &Path, extra: &[&str]) -> std::process::Output {
    let config_path = base.join("config.toml");
    write_isolated_config(&config_path, base);

    let mut args = vec![
        "cache",
        "gc",
        "--config",
        config_path.to_str().expect("utf-8 config path"),
    ];
    args.extend_from_slice(extra);

    Command::new(get_binary_path())
        .args(&args)
        .env_remove("MSVC_KIT_DIR")
        .output()
        .expect("run msvc-kit cache gc")
}

fn blob_count(base: &Path) -> usize {
    let store = base.join("cache").join("blobs").join("sha256");
    let mut count = 0;
    let mut stack = vec![store];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|_| panic!("read {dir:?}")) {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                count += 1;
            }
        }
    }
    count
}

fn run_cache_import(base: &Path) -> PathBuf {
    let source = base.join("payload.bin");
    std::fs::write(&source, b"gc-default-dry-run-regression-payload").unwrap();
    let config_path = base.join("config.toml");
    write_isolated_config(&config_path, base);
    let output = Command::new(get_binary_path())
        .args([
            "cache",
            "import",
            source.to_str().expect("utf-8 path"),
            "--config",
            config_path.to_str().expect("utf-8 path"),
        ])
        .env_remove("MSVC_KIT_DIR")
        .output()
        .expect("run msvc-kit cache import");
    assert!(
        output.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    source
}

#[test]
fn cache_gc_is_dry_run_by_default_and_deletes_only_with_flag() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_path = base.path().to_path_buf();

    // One unreferenced blob (source deleted after import).
    let source = run_cache_import(&base_path);
    std::fs::remove_file(&source).unwrap();

    let before = blob_count(&base_path);
    assert_eq!(before, 1, "import should publish exactly one blob");

    // Default: no flag -> dry run, nothing deleted.
    let out = run_cache_gc(&base_path, &[]);
    assert!(out.status.success(), "gc failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("dry run - nothing deleted (pass --apply to delete)"),
        "default gc must report dry-run, got: {stdout}"
    );
    assert_eq!(
        blob_count(&base_path),
        before,
        "default gc must not delete blobs"
    );

    // Explicit --apply -> actually sweeps the unreferenced blob.
    let out = run_cache_gc(&base_path, &["--apply"]);
    assert!(out.status.success(), "gc --apply failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("pass --apply to delete"),
        "apply ran as dry run"
    );
    assert_eq!(
        blob_count(&base_path),
        0,
        "--apply must delete unreferenced blobs, output: {stdout}"
    );
}

#[test]
fn cache_gc_force_help_documents_apply_flag() {
    let config_path = tempfile::tempdir().expect("tempdir");
    write_isolated_config(&config_path.path().join("config.toml"), config_path.path());
    let out = Command::new(get_binary_path())
        .args([
            "cache",
            "gc",
            "--help",
            "--config",
            config_path
                .path()
                .join("config.toml")
                .to_str()
                .expect("utf-8 config"),
        ])
        .output()
        .expect("run msvc-kit cache gc --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("--apply"),
        "cache gc help must document --apply, got: {help}"
    );
    assert!(
        !help.contains("--dry-run") || help.contains("default"),
        "help should present dry-run as the default, got: {help}"
    );
}
