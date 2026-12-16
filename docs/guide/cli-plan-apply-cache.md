# Plan, Apply & Cache Commands

This page documents the transactional install surface added on top of the
original `download` / `setup` / `list` workflow. All commands are available in
the CLI built from this revision.

## Install plans (`msvc-kit plan`)

`plan` resolves the requested selection against the Visual Studio manifest and
prints an install plan. It never downloads payloads, never creates the target
tree, and never changes the persistent cache unless noted below.

```bash
msvc-kit plan [options]
```

| Option | Meaning |
|--------|---------|
| `--msvc-version`, `--sdk-version` | Pin versions; otherwise config defaults / latest |
| `--target`, `-t`, `--dir` | Installation root (default: configured install dir) |
| `--arch`, `--host-arch` | Target and compiler host architecture |
| `--no-msvc`, `--no-sdk` | Restrict the plan to one component |
| `--include-component COMPONENT` | Repeatable opt-in: `spectre`, `mfc`, `atl`, `asan`, `uwp`, `custom:<pattern>` |
| `--exclude-pattern PATTERN` | Repeatable case-insensitive package-name substring exclusion |
| `--vs-channel CHANNEL` | `18`/`2026`/`17`/`2022` or an explicit http(s) manifest URL |
| `--profile PROFILE` | Build profile (see below) |
| `--format text\|json` | Output format (default `text`) |
| `--output FILE` | Write the plan JSON to a file instead of stdout |
| `--no-cache` | Use a fresh temporary manifest cache; never read or write the normal cache |

Text output includes `plan_id`, target root, warnings, blocking conflicts and
planned actions. JSON output is the canonical `msvc-kit.install-plan.v1`
document. A plan with blocking conflicts is still printed for inspection, but
`apply` refuses it.

Writing a plan document does not install anything. The plan records the
resolved selection, source identities, expected SHAs and observations needed
to validate it later.

## Applying plans (`msvc-kit apply`)

```bash
msvc-kit apply PLAN_FILE [--check-only] [--prune-profile PROFILE]
```

`apply` performs these checks before mutating anything:

1. Load the plan file and verify the schema plus its content identity/hash.
2. Refuse plans containing blocking conflicts.
3. Re-fetch the Visual Studio manifest (cache-assisted) and compare the digest
   with the one recorded in the plan.
4. Re-hash cached payloads that the plan planned to reuse.
5. Compare the target volume's free space with the plan's download estimate.

If any observation no longer matches, the plan is reported as stale and the
command exits without installing; regenerate it with `msvc-kit plan`.

`--check-only` stops after revalidation. Execution uses the versions, URLs and
SHA256 digests pinned in the plan; it does not re-resolve "latest". Downloads
are verified before the transaction stages or replaces files.

`--prune-profile` selects a staging-only pruning profile (default `full`).

### Build profiles

`--profile` on `plan` is driven by `msvc-kit.build-profile.v1` package documents:

| Profile | Effect |
|---------|--------|
| `c-native` | Minimal native C compilation target |
| `cpp-native` | Conventional native C++ (MSVC + SDK) |
| `cpp-desktop` | Desktop C++ with Windows SDK headers/libs emphasized |
| `cpp-mfc` | Declares MFC/ATL intent (these are in the standard set) |
| `cpp-spectre` | Adds the Spectre-mitigated component |
| `cross-arm64` | Pins the target architecture to `arm64` |

## Pruning profiles (`--prune-profile`)

`download` and `apply` accept `--prune-profile full|portable|minimal|custom`.
Pruning runs only on the staged file list before commit, is recorded in the
transaction journal, and never deletes files already installed outside the
transaction.

| Profile | Built-in behavior |
|---------|-------------------|
| `full` (default) | No pruning |
| `portable` | Removes MSVC telemetry executables/DLLs and SDK libraries for architectures the plan did not select |
| `minimal` | No built-in rules in this revision |
| `custom` | No built-in rules in this revision; library callers can pass rule documents through `plan_rules` |

## Interrupted installs and recovery

Installs run through a file-level transaction with a write-ahead journal.
If a run is interrupted, the next install invocation automatically calls
`recover_pending` and restores or parks the previous state. There is no
separate `msvc-kit recover` command; when the CLI says a workspace needs
recovery, rerun the install rather than deleting the journal by hand.

## Content-addressed cache (`msvc-kit cache`)

The blob store is SHA-256 keyed and lives beside the configured manifest cache
(`msvc-kit config` prints the cache root currently in use).

```bash
msvc-kit cache import FILE [FILE ...]
msvc-kit cache verify [DIGEST ...]
msvc-kit cache gc [--apply]
```

- `import` re-hashes the actual bytes after copying, publishes atomically, and
  reports `imported` or `already present`. An existing blob is re-verified
  before it is reported as present.
- `verify` re-hashes every blob (or only the supplied digests) and quarantines
  mismatches.
- `gc` is a dry run by default: it reports swept/kept blobs without deleting.
  `--apply` performs deletion. Unreadable pins fail closed (no sweep), young
  blobs are retained, reparse points in the shard tree are skipped, and GC
  never follows links out of the cache root.

## Installed-tree maintenance

`clean`, `verify` and `repair` are manifest-driven. `clean` deletes only
recorded files whose bytes still match their install-time SHA256; modified or
unrecorded files are kept and reported. `--cache` is an explicit, separate
deletion of the download cache. Legacy installations without an installed
manifest are not removed by component clean.

`verify` (alias `check`) reports `missing`, `modified` and `extra` files in the
selected installation and exits non-zero when differences exist;
`--format json` produces machine-readable output. `repair` re-extracts the
recorded source payloads from the local `downloads/` cache through a
transaction and fails closed if a payload is missing or no longer matches its
digest.

## Library API

The corresponding public APIs are re-exported from the crate root:
`create_install_plan`, `create_install_plan_with_profile`,
`load_and_verify_plan`, `revalidate_plan`, `apply_install_plan`,
`apply_install_plan_with_cache`, `BuildProfile`, `PruningProfile`,
`BlobStore`, `verify_installed_tree`, `detect_installed_mutation`, and the
`ToolchainProvider` / `BuildToolProvider` traits.

Detection helpers currently cover MSVC, the Windows SDK and build tools
(CMake / Ninja / NASM). `ToolchainKind` also declares `Llvm` and `MinGw`, but
there is no LLVM or MinGW layout detector in this revision.
