//! Minimal internal data contracts for the install pipeline (spec 03 §3).
//!
//! The install plan document is public (the CLI plans and applies it). These documents are internal for now
//! (`pub(crate)`): they give P03+ a stable serialization target without yet
//! committing the public library API to evolving shapes. They land ahead of
//! their consumers (transaction and ownership code lands in P03), so the
//! unused-item lint is silenced at the module root until then.
#![allow(dead_code)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub(crate) const INSTALL_RECEIPT_SCHEMA: &str = "msvc-kit.install-receipt.v1";
pub(crate) const OWNERSHIP_INDEX_SCHEMA: &str = "msvc-kit.ownership.v2";
/// The schema version written by the pre-v2 installer, whose `owners` field
/// held *package* IDs rather than install IDs. Only read for migration.
pub(crate) const OWNERSHIP_INDEX_SCHEMA_V1: &str = "msvc-kit.ownership.v1";
pub(crate) const TRANSACTION_JOURNAL_SCHEMA: &str = "msvc-kit.transaction-journal.v1";
pub const INSTALLED_MANIFEST_SCHEMA: &str = "msvc-kit.installed-manifest.v1";
/// The cleanup journal schema (`msvc-kit.cleanup.v1`).
pub(crate) const CLEANUP_JOURNAL_SCHEMA: &str = "msvc-kit.cleanup.v1";

/// One file of the final installed tree (spec 03 §3.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledFileEntry {
    /// Root-relative path (forward slashes for stable cross-tool records).
    pub path: String,
    pub size: u64,
    pub sha256: String,
    /// Packages that produced this file in the latest install.
    pub owners: Vec<String>,
    /// `file` today; directory existence is not part of integrity.
    pub kind: String,
}

/// Component selection a manifest covers (for scoped clean/verify/repair).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSelection {
    /// `msvc` or `sdk`.
    pub component: String,
    /// Full installed version (e.g. `14.44.34823` / `10.0.28000.0`).
    pub version: String,
    pub host_arch: String,
    pub target_arch: String,
}

/// One source payload that produced the installed tree. Repair reads the same
/// file name from the local download cache and re-verifies its digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPayload {
    pub file_name: String,
    pub sha256: String,
    pub size: u64,
}

/// The installed manifest document (`msvc-kit.installed-manifest.v1`): the
/// authoritative per-file digest record of what the last install left on
/// disk, used for ownership decisions and later integrity verification.
///
/// New fields are optional so manifests written before they existed still
/// load; consumers treat a missing selection/payload list as "unknown".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledManifest {
    pub schema: String,
    /// Install (transaction) identifier that produced this manifest.
    pub install_id: String,
    pub files: Vec<InstalledFileEntry>,
    /// Component selection this manifest covers.
    #[serde(default)]
    pub selection: Option<ManifestSelection>,
    /// Source payloads for repair (file name + digest in the download cache).
    #[serde(default)]
    pub payloads: Vec<ManifestPayload>,
}

/// One install's ownership claim on a path: which install claims the file and
/// which packages within that install contributed it.
///
/// The install ID is the persistent ownership identity used for shared-file
/// protection; `package_ids` is package attribution *within that install*
/// (the same attribution carried by `InstalledFileEntry.owners`). Package
/// attribution and install ownership are deliberately distinct: uninstalling
/// one install must never remove another install's claim, and a claim is keyed
/// by install ID so a manifest-driven uninstall can remove exactly its own
/// claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnershipClaim {
    pub install_id: String,
    pub package_ids: Vec<String>,
}

/// Per-file ownership record (spec 03 §3.6). Several installs may reference
/// the same path only when they agree on its SHA256; conflicting digests are
/// represented as `unresolved` so cleanup fails closed instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnershipEntry {
    /// Root-relative path, lowercase-canonical for stable indexing.
    pub path: String,
    /// Current SHA256 of the file on disk, when present.
    pub sha256: Option<String>,
    /// Kind: `file` today; directories are recorded only for existence.
    pub kind: String,
    /// Install-scoped ownership claims on this path.
    pub claims: Vec<OwnershipClaim>,
    /// True when ownership could not be reconstructed reliably (a legacy
    /// index or conflicting manifest digests left the owner unknown). An
    /// unresolved entry is never deleted by cleanup: the path is protected
    /// until a human resolves it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolved: bool,
}

/// The ownership index document (`msvc-kit.ownership.v2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnershipIndexDocument {
    pub schema: String,
    pub entries: Vec<OwnershipEntry>,
}

impl OwnershipIndexDocument {
    /// Canonicalize a root-relative path the way the index keys entries.
    pub(crate) fn canonical_key(path: &str) -> String {
        path.replace('\\', "/").to_lowercase()
    }

    /// Look up the entry for a root-relative path.
    pub(crate) fn entry(&self, path: &str) -> Option<&OwnershipEntry> {
        let key = Self::canonical_key(path);
        self.entries.iter().find(|entry| entry.path == key)
    }

    /// Whether the entry for `path` is unresolved (unknown owner; must never
    /// be deleted by cleanup).
    pub(crate) fn is_unresolved(&self, path: &str) -> bool {
        self.entry(path).is_some_and(|entry| entry.unresolved)
    }

    /// Install IDs (other than `install_id`) that claim `path` in this index.
    pub(crate) fn other_claimants(&self, path: &str, install_id: &str) -> Vec<String> {
        self.entry(path)
            .map(|entry| {
                entry
                    .claims
                    .iter()
                    .filter(|claim| claim.install_id != install_id)
                    .map(|claim| claim.install_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `install_id` claims `path` in this index.
    pub(crate) fn has_claim(&self, path: &str, install_id: &str) -> bool {
        self.entry(path).is_some_and(|entry| {
            entry
                .claims
                .iter()
                .any(|claim| claim.install_id == install_id)
        })
    }
}

/// A pre-v2 ownership index (`msvc-kit.ownership.v1`) as written by the
/// installer before install-scoped claims existed. Its `owners` field holds
/// **package** IDs, not install IDs, so it is never interpreted as install
/// ownership; it is read only to be migrated (its package attribution feeds
/// the per-install claims reconstructed from installed manifests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnershipIndexDocumentV1 {
    pub schema: String,
    pub entries: Vec<OwnershipEntryV1>,
}

/// One v1 ownership record (package-ID attribution in `owners`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnershipEntryV1 {
    pub path: String,
    pub sha256: Option<String>,
    pub kind: String,
    /// Package IDs that produced this path (NOT install IDs).
    pub owners: Vec<String>,
}

/// Journal transaction state machine (spec 02 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransactionState {
    Created,
    Planned,
    Acquiring,
    Acquired,
    Extracting,
    Extracted,
    Pruning,
    Validating,
    ReadyToCommit,
    Committing,
    Committed,
    Failed,
    Aborted,
    RollingBack,
    RolledBack,
    NeedsRecovery,
}

/// Journal event kinds (spec 03 §3.7); write-ahead events precede the file
/// operations they describe, completion events follow them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JournalEventKind {
    WillBackup,
    BackupDone,
    WillInstall,
    InstallDone,
    FileRemoved,
    ReceiptCommitted,
    Committed,
    RolledBack,
}

/// One journal record with its sequence number for replay ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JournalEvent {
    pub sequence: u64,
    pub kind: JournalEventKind,
    /// Root-relative path the event concerns.
    pub path: String,
    /// Expected hash before (Will*) or after (Done/Committed) the operation.
    pub hash: Option<String>,
    /// Exact backup file name within the transaction backup dir, when this
    /// event backs up a replaced file. Lets recovery pick the *precise*
    /// backup instead of fuzzy suffix matching (P1: `a/b` vs `a__b`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_name: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

/// The transaction journal document (`msvc-kit.transaction-journal.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransactionJournalDocument {
    pub schema: String,
    pub transaction_id: String,
    pub plan_id: String,
    /// Normalized target root identity the transaction mutates.
    pub target_root: String,
    /// Staging directory (same volume as `target_root`).
    pub staging_path: String,
    /// Backup directory for replaced owned files.
    pub backup_path: String,
    pub state: TransactionState,
    pub events: Vec<JournalEvent>,
    pub updated_at: DateTime<Utc>,
}

/// Result of one applied install (`msvc-kit.install-receipt.v1`).
///
/// This extends the acquisition provenance in
/// [`crate::toolchain_lock::InstallationReceipt`] with transaction outcome and
/// installed-tree identity; it records what happened, never what was asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallReceiptDocument {
    pub schema: String,
    pub install_id: String,
    pub transaction_id: String,
    pub component: String,
    pub version: String,
    pub arch: String,
    pub host_arch: String,
    /// Source payload identities actually consumed (downloaded or reused).
    pub source_payloads: Vec<SourcePayload>,
    /// Extractor backend identifier actually used (e.g. `msiexec-a`).
    pub extractor_backend: String,
    /// Pruning profile and rule version applied.
    pub pruning: Option<String>,
    /// SHA256 over the installed manifest document.
    pub installed_manifest_digest: Option<String>,
    /// Final commit status of the transaction.
    pub commit_status: String,
    pub completed_at: DateTime<Utc>,
}

/// One consumed payload in an install receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcePayload {
    pub file_name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// `downloaded` or `reused-cache`.
    pub acquisition: String,
}

/// One file's resolution outcome during a manifest-driven uninstall.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum CleanupResolution {
    /// The file was physically deleted (identity-verified).
    Removed,
    /// The file was already absent.
    Missing,
    /// The file was kept because its bytes no longer match the manifest.
    Modified,
    /// The file was kept because another install still claims it.
    Shared,
    /// The file was kept because the path is a directory/reparse point.
    NotRegular,
    /// The file was kept because ownership is unresolved and cannot be
    /// safely decided (fail closed).
    Unresolved,
    /// The file could not be resolved due to an operational failure; it is
    /// retryable and its manifest must not be retired.
    Failed,
}

/// The cleanup journal (`msvc-kit.cleanup.v1`): the explicit, recoverable
/// state of a manifest-driven uninstall. Written write-ahead with the pending
/// path list, updated as each file resolves, and persisted with the final
/// outcome so an interrupted or failed cleanup can be resumed or reported
/// accurately instead of silently losing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CleanupJournalDocument {
    pub schema: String,
    pub install_id: String,
    /// Paths not yet resolved (relative, canonical).
    pub pending: Vec<String>,
    /// Resolved paths with their outcome, in processing order.
    pub resolved: Vec<CleanupResolutionEntry>,
    /// Operational failures (I/O, quarantine, persistence) that must keep
    /// the manifest and ownership claims intact.
    pub errors: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

/// One resolved path in a cleanup journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CleanupResolutionEntry {
    pub path: String,
    pub outcome: CleanupResolution,
    pub detail: Option<String>,
}

#[cfg(test)]
mod golden_tests {
    use super::*;

    #[test]
    fn installed_manifest_golden_round_trip() {
        let json = r#"{
          "schema": "msvc-kit.installed-manifest.v1",
          "install_id": "tx-1",
          "files": [
            {
              "path": "VC/Tools/MSVC/14.44/bin/Hostx64/x64/cl.exe",
              "size": 123456,
              "sha256": "abc",
              "owners": ["Microsoft.VC.14.44.Tools.HostX64.TargetX64"],
              "kind": "file"
            }
          ]
        }"#;
        let manifest: InstalledManifest = serde_json::from_str(json).unwrap();
        assert_eq!(manifest.schema, INSTALLED_MANIFEST_SCHEMA);
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].size, 123456);
        let reencoded = serde_json::to_string(&manifest).unwrap();
        assert_eq!(
            manifest,
            serde_json::from_str::<InstalledManifest>(&reencoded).unwrap()
        );
        let mut value =
            serde_json::from_value::<serde_json::Value>(serde_json::to_value(&manifest).unwrap())
                .unwrap();
        value["extra"] = serde_json::Value::Bool(true);
        assert!(serde_json::from_value::<InstalledManifest>(value).is_err());
    }

    #[test]
    fn ownership_index_golden_round_trip() {
        let json = r#"{
          "schema": "msvc-kit.ownership.v2",
          "entries": [
            {
              "path": "vc/tools/msvc/14.44/bin/hostx64/x64/cl.exe",
              "sha256": "abc",
              "kind": "file",
              "claims": [
                {
                  "install_id": "install-1",
                  "package_ids": ["Microsoft.VC.14.44.Tools.HostX64.TargetX64"]
                },
                {
                  "install_id": "install-2",
                  "package_ids": ["Microsoft.VC.14.44.Tools.HostX64.TargetX64"]
                }
              ]
            },
            {
              "path": "windows kits/10/include/10.0.26100.0/um/windows.h",
              "sha256": null,
              "kind": "file",
              "claims": [
                { "install_id": "install-1", "package_ids": ["Windows.Kits.10"] }
              ]
            }
          ]
        }"#;
        let index: OwnershipIndexDocument = serde_json::from_str(json).unwrap();
        assert_eq!(index.schema, OWNERSHIP_INDEX_SCHEMA);
        assert_eq!(index.entries.len(), 2);
        assert_eq!(index.entries[0].claims.len(), 2);
        assert_eq!(index.entries[0].claims[1].install_id, "install-2");
        assert!(index.entries[1].sha256.is_none());
        assert!(!index.entries[0].unresolved);
        let reencoded = serde_json::to_string(&index).unwrap();
        assert_eq!(
            index,
            serde_json::from_str::<OwnershipIndexDocument>(&reencoded).unwrap()
        );
        // Unknown fields are refused.
        let mut value =
            serde_json::from_value::<serde_json::Value>(serde_json::to_value(&index).unwrap())
                .unwrap();
        value["extra"] = serde_json::Value::Bool(true);
        assert!(serde_json::from_value::<OwnershipIndexDocument>(value).is_err());
    }

    /// A v1 index (package IDs in `owners`) is not deserialized into the v2
    /// model; it is only readable through the explicit migration reader.
    #[test]
    fn v1_ownership_index_is_not_deserialized_as_v2() {
        let json = r#"{
          "schema": "msvc-kit.ownership.v1",
          "entries": [
            {
              "path": "vc/tools/msvc/14.44/bin/hostx64/x64/cl.exe",
              "sha256": "abc",
              "kind": "file",
              "owners": ["Microsoft.VC.14.44.Tools.HostX64.TargetX64"]
            }
          ]
        }"#;
        let v1: OwnershipIndexDocumentV1 = serde_json::from_str(json).unwrap();
        assert_eq!(v1.schema, OWNERSHIP_INDEX_SCHEMA_V1);
        assert_eq!(v1.entries[0].owners.len(), 1);
        assert_eq!(
            v1.entries[0].owners[0],
            "Microsoft.VC.14.44.Tools.HostX64.TargetX64"
        );
        // The v2 reader refuses a document with an `owners` field it does not
        // know (deny_unknown_fields), so a v1 index can never be silently
        // parsed as v2.
        assert!(serde_json::from_str::<OwnershipIndexDocument>(json).is_err());
    }

    #[test]
    fn transaction_journal_golden_round_trip() {
        let json = r#"{
          "schema": "msvc-kit.transaction-journal.v1",
          "transaction_id": "tx-1",
          "plan_id": "sha256:plan",
          "target_root": "C:/tools/msvc",
          "staging_path": "C:/tools/msvc/.msvc-kit/transactions/tx-1/staging",
          "backup_path": "C:/tools/msvc/.msvc-kit/transactions/tx-1/backup",
          "state": "committing",
          "events": [
            {
              "sequence": 1,
              "kind": "will_backup",
              "path": "vc/tools/msvc/14.44/bin/cl.exe",
              "hash": "old",
              "recorded_at": "2026-11-22T00:00:01Z"
            },
            {
              "sequence": 2,
              "kind": "backup_done",
              "path": "vc/tools/msvc/14.44/bin/cl.exe",
              "hash": null,
              "recorded_at": "2026-11-22T00:00:02Z"
            }
          ],
          "updated_at": "2026-11-22T00:00:03Z"
        }"#;
        let journal: TransactionJournalDocument = serde_json::from_str(json).unwrap();
        assert_eq!(journal.state, TransactionState::Committing);
        assert_eq!(journal.events[0].kind, JournalEventKind::WillBackup);
        assert_eq!(journal.events[1].kind, JournalEventKind::BackupDone);
        let reencoded = serde_json::to_string(&journal).unwrap();
        assert_eq!(
            journal,
            serde_json::from_str::<TransactionJournalDocument>(&reencoded).unwrap()
        );
        // Every state name from the spec round-trips.
        for state in [
            TransactionState::Created,
            TransactionState::Planned,
            TransactionState::Acquiring,
            TransactionState::Acquired,
            TransactionState::Extracting,
            TransactionState::Extracted,
            TransactionState::Pruning,
            TransactionState::Validating,
            TransactionState::ReadyToCommit,
            TransactionState::Committing,
            TransactionState::Committed,
            TransactionState::Failed,
            TransactionState::Aborted,
            TransactionState::RollingBack,
            TransactionState::RolledBack,
            TransactionState::NeedsRecovery,
        ] {
            let text = serde_json::to_string(&state).unwrap();
            assert_eq!(
                state,
                serde_json::from_str::<TransactionState>(&text).unwrap()
            );
        }
    }

    #[test]
    fn install_receipt_golden_round_trip() {
        let json = r#"{
          "schema": "msvc-kit.install-receipt.v1",
          "install_id": "install-1",
          "transaction_id": "tx-1",
          "component": "msvc",
          "version": "14.44.34823",
          "arch": "x64",
          "host_arch": "x64",
          "source_payloads": [
            {
              "file_name": "Microsoft.VC.14.44.Tools.HostX64.TargetX64.vsix",
              "url": "https://download.visualstudio.microsoft.com/download/pr/x/x.vsix",
              "sha256": "abc",
              "size": 1048576,
              "acquisition": "downloaded"
            }
          ],
          "extractor_backend": "zip-vsix",
          "pruning": "portable@1",
          "installed_manifest_digest": "sha256:tree",
          "commit_status": "committed",
          "completed_at": "2026-11-22T00:00:04Z"
        }"#;
        let receipt: InstallReceiptDocument = serde_json::from_str(json).unwrap();
        assert_eq!(receipt.schema, INSTALL_RECEIPT_SCHEMA);
        assert_eq!(receipt.source_payloads[0].acquisition, "downloaded");
        assert_eq!(
            receipt.installed_manifest_digest.as_deref(),
            Some("sha256:tree")
        );
        let reencoded = serde_json::to_string(&receipt).unwrap();
        assert_eq!(
            receipt,
            serde_json::from_str::<InstallReceiptDocument>(&reencoded).unwrap()
        );
    }
}
