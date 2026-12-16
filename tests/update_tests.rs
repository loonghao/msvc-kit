//! Tests for the self-update feature (axoupdater integration)
//!
//! These tests validate the update subcommand CLI interface and configuration.
//! Network-dependent tests are intentionally avoided for CI stability.

use rstest::rstest;
use std::process::Command;

/// Path to the msvc-kit binary, provided by Cargo at compile time.
///
/// `env!("CARGO_BIN_EXE_msvc-kit")` resolves to the exact built binary
/// regardless of the target-dir layout. Deriving it from `current_exe()` is
/// fragile: on some runners integration tests live under
/// `target/<profile>/build/<pkg>/<hash>/out/` rather than `target/<profile>/deps/`.
fn binary_path() -> &'static str {
    env!("CARGO_BIN_EXE_msvc-kit")
}

/// Helper function to run msvc-kit command and capture output
fn run_command(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(binary_path()).args(args).output()
}

#[test]
fn test_update_help_exits_zero() {
    // update --help should exit with code 0
    let output = run_command(&["update", "--help"]).expect("Failed to run msvc-kit update --help");

    assert!(
        output.status.success(),
        "Expected exit code 0 for update --help, got: {:?}",
        output.status.code()
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Update") || stdout.contains("update"),
        "Expected update help output to contain 'update'"
    );
}

#[test]
fn test_update_help_shows_check_flag() {
    let output = run_command(&["update", "--help"]).expect("Failed to run msvc-kit update --help");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("--check"),
        "Expected update help to show --check flag"
    );
}

#[test]
fn test_update_help_shows_version_flag() {
    let output = run_command(&["update", "--help"]).expect("Failed to run msvc-kit update --help");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("--version"),
        "Expected update help to show --version flag"
    );
}

#[rstest]
#[case("update")]
fn test_update_subcommand_is_registered(#[case] cmd: &str) {
    // Verify the update subcommand appears in the main help
    let output = run_command(&["--help"]).expect("Failed to run msvc-kit --help");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains(cmd),
        "Expected main help to list '{}' subcommand",
        cmd
    );
}

#[cfg(feature = "self-update")]
mod axoupdater_config_tests {
    use axoupdater::{AxoUpdater, ReleaseSource, ReleaseSourceType};

    #[test]
    fn test_release_source_configuration() {
        let source = ReleaseSource {
            release_type: ReleaseSourceType::GitHub,
            owner: "loonghao".to_string(),
            name: "msvc-kit".to_string(),
            app_name: "msvc-kit".to_string(),
        };

        assert_eq!(source.owner, "loonghao");
        assert_eq!(source.name, "msvc-kit");
        assert_eq!(source.app_name, "msvc-kit");
        assert_eq!(source.release_type, ReleaseSourceType::GitHub);
    }

    #[test]
    fn test_updater_creation_with_source() {
        let source = ReleaseSource {
            release_type: ReleaseSourceType::GitHub,
            owner: "loonghao".to_string(),
            name: "msvc-kit".to_string(),
            app_name: "msvc-kit".to_string(),
        };

        let mut updater = AxoUpdater::new_for("msvc-kit");
        updater.set_release_source(source);

        // Setting current version should not error for valid semver
        let result = updater.set_current_version("0.2.5".parse().unwrap());
        assert!(
            result.is_ok(),
            "set_current_version should succeed for valid semver"
        );
    }

    #[test]
    fn test_update_request_variants() {
        use axoupdater::UpdateRequest;

        // Test Latest
        let _latest = UpdateRequest::Latest;

        // Test SpecificVersion
        let _specific = UpdateRequest::SpecificVersion("1.0.0".to_string());

        // Test SpecificTag
        let _tag = UpdateRequest::SpecificTag("v1.0.0".to_string());

        // Test LatestMaybePrerelease
        let _pre = UpdateRequest::LatestMaybePrerelease;
    }

    #[test]
    fn test_set_github_token_configures_auth() {
        let source = ReleaseSource {
            release_type: ReleaseSourceType::GitHub,
            owner: "loonghao".to_string(),
            name: "msvc-kit".to_string(),
            app_name: "msvc-kit".to_string(),
        };

        let mut updater = AxoUpdater::new_for("msvc-kit");
        updater.set_release_source(source);
        updater.set_github_token("test-token-123");

        // Verify updater is still functional after setting token
        let result = updater.set_current_version("0.2.5".parse().unwrap());
        assert!(
            result.is_ok(),
            "set_current_version should succeed after setting github token"
        );
    }

    #[test]
    fn test_set_github_token_empty_string_does_not_panic() {
        let mut updater = AxoUpdater::new_for("msvc-kit");
        updater.set_github_token("");

        let result = updater.set_current_version("0.2.5".parse().unwrap());
        assert!(result.is_ok());
    }
}
