# List & Clean Commands

## List Command

The `list` command shows installed and available versions.

### List Installed Versions

```bash
msvc-kit list
```

Output:
```
Installed versions in C:\msvc-kit

MSVC Compiler:
  - 14.44.34823

Windows SDK:
  - 10.0.26100.0
```

### List Available Versions

```bash
msvc-kit list --available

# Query a specific Visual Studio channel
msvc-kit list --available --vs-channel 2026
```

The command prints which Visual Studio channel served the versions. See
[Visual Studio Versions & Channels](./vs-versions.md) for channel selection.

Output (`--available` prints only the newest version of each component, not a
full list):

```
Fetching available versions from Microsoft...

Visual Studio channel: Visual Studio 2026 (v18)

Latest MSVC version: 14.44.34823
Latest Windows SDK version: 10.0.26100.0
```

Use the [library API](../api/library.md) (`list_available_versions`) to get the
full `msvc_versions` / `sdk_versions` vectors.

## Clean Command

The `clean` command removes installed components and cache.

### Remove Specific Version

```bash
# Remove specific MSVC version
msvc-kit clean --msvc-version 14.44

# Remove specific SDK version
msvc-kit clean --sdk-version 10.0.26100.0
```

### Remove All Versions

```bash
msvc-kit clean --all
```

### Clear Download Cache

```bash
# Clear cache only
msvc-kit clean --cache

# Remove all and clear cache
msvc-kit clean --all --cache
```

### What Gets Deleted

Clean is manifest-driven (the portable equivalent of the MSI File table). Each
selection has a JSON manifest under `.msvc-kit/installed-manifests/` listing
its files, their SHA256 digests, the selection, and the source payloads.

| Option | Deletes |
|--------|---------|
| `--msvc-version X` | Recorded files whose bytes still match the MSVC X manifest |
| `--sdk-version X` | Recorded files whose bytes still match the SDK X manifest |
| `--all` | Recorded files from every installed manifest |
| `--cache` | `downloads/` directory (explicit, separate cache deletion) |

Modified or unrecorded files are never deleted; they are counted and printed
as `kept modified`. Empty directories are removed only after their recorded
files are gone. Legacy installations without an installed manifest are not
deleted by component clean; use `--cache` to drop only the download cache.

### Verify and Repair

```bash
msvc-kit verify                 # text output; non-zero on any difference
msvc-kit verify --format json   # structured output for automation
msvc-kit repair                 # replay cached payloads through a transaction
```

`verify` checks the selected manifest and reports `missing`, `modified`, and
`extra` files. Extra-file scan is scoped to directories that contain manifest
entries; sibling version/component trees belong to other selections and are
out of scope. `repair` re-extracts recorded payloads from the local
`downloads/` cache, skipping files that are already correct and backing up
files it replaces. It fails closed if a recorded payload is missing or no
longer matches its digest.

### Planning, Applying, and the Blob Cache

The transactional install surface is documented in
[Plan, Apply & Cache](./cli-plan-apply-cache.md): `plan` produces a reusable
install document, `apply` verifies and executes it, `cache import|verify|gc`
manages the SHA-256 blob store, and interrupted installs recover automatically
on the next install invocation.

### Dry Run

There is no dry-run flag for clean; use `verify` to inspect drift first:

```powershell
ls "$env:LOCALAPPDATA\loonghao\msvc-kit\data"
```

## Disk Space

Check disk usage:

```powershell
# PowerShell
Get-ChildItem -Path "$env:LOCALAPPDATA\loonghao\msvc-kit\data" -Recurse |
  Measure-Object -Property Length -Sum |
  Select-Object @{N='Size (GB)';E={[math]::Round($_.Sum/1GB, 2)}}
```

Typical sizes:
- MSVC compiler: ~1-2 GB
- Windows SDK: ~2-3 GB
- Download cache: ~1-3 GB (can be cleared)
