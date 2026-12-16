#!/usr/bin/env python3
"""Write SYMBOLS-MANIFEST.json for a verified EXE/PDB pair.

Standard library only. Run from the release job after `symbols_check.py` has
verified the EXE/PDB pair. Inputs are explicit so the manifest is reproducible.

The manifest writer independently re-checks the complete CodeView identity
(GUID *and* Age) and the RSDS-recorded PDB basename before writing anything.
It never emits a manifest that describes an invalid pair as valid.

Usage:
    python scripts/symbols_manifest.py \
        --exe <path> --pdb <path> --tag <tag> --sha <commit> \
        --rustc <rustc -Vv text file> --target <triple> --output <json>
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys

# Import the already-validated PE/PDB readers from the sibling script.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
try:
    from symbols_check import (  # noqa: E402
        resolve_pdb_path,
        resolve_streams,
        read_pe_codeview,
        read_pdb_guid_age,
        scan_source_paths,
    )
except ImportError as exc:  # pragma: no cover
    raise SystemExit(f"cannot import symbols_check: {exc}")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_rustc_version(text):
    """Extract host, release and commit-hash from `rustc -Vv` output."""
    out = {}
    for line in text.splitlines():
        if ":" in line:
            key, _, val = line.partition(":")
            key = key.strip()
            if key in ("host", "release", "commit-hash", "LLVM version"):
                out[key.replace(" ", "_").lower()] = val.strip()
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--exe", required=True)
    ap.add_argument("--pdb", required=True)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--target", required=True)
    ap.add_argument("--rustc", default=None,
                    help="Path to a file containing `rustc -Vv` output")
    ap.add_argument("--profile", default="release")
    ap.add_argument("--output", required=True)
    args = ap.parse_args(argv)

    for path in (args.exe, args.pdb):
        if not os.path.exists(path):
            raise SystemExit(f"missing file: {path}")

    try:
        pe = read_pe_codeview(args.exe)
    except (OSError, ValueError) as exc:
        raise SystemExit(f"cannot parse EXE: {exc}")
    cv = pe["codeview"]
    if cv is None:
        raise SystemExit("EXE has no CodeView RSDS record")
    try:
        _, expected_name = resolve_pdb_path(args.exe, cv, args.pdb)
        page_size, streams, _ = resolve_streams(args.pdb)
        idr = read_pdb_guid_age(args.pdb, streams=streams, page_size=page_size)
    except (OSError, ValueError) as exc:
        raise SystemExit(f"cannot verify PDB identity: {exc}")

    guid_match = cv["guid_bytes"] == idr["guid_bytes"]
    age_match = cv["age"] == idr["age"]
    if not (guid_match and age_match):
        raise SystemExit(
            "refusing to write manifest: incomplete EXE/PDB identity match "
            f"(guid_match={guid_match}, age_match={age_match}; "
            f"EXE GUID={cv['guid_hex']} Age={cv['age']}, "
            f"PDB GUID={idr['guid_hex']} Age={idr['age']})"
        )

    toolchain = {}
    if args.rustc and os.path.exists(args.rustc):
        with open(args.rustc, encoding="utf-8", errors="replace") as f:
            toolchain = parse_rustc_version(f.read())

    try:
        source_paths = len(scan_source_paths(args.pdb))
    except (OSError, ValueError):  # Optional diagnostic for the manifest.
        source_paths = None

    manifest = {
        "schema": "msvc-kit-debug-symbols/1",
        "release_tag": args.tag,
        "source_commit_sha": args.sha,
        "target_triple": args.target,
        "rustc": toolchain or None,
        "profile": args.profile,
        "compiler_settings": {
            "lto": True,
            "opt-level": "z",
            "debug": 2,
            "strip": False,
            "split-debuginfo": "packed",
        },
        "exe": {
            "name": os.path.basename(args.exe),
            "sha256": sha256(args.exe),
            "size": os.path.getsize(args.exe),
        },
        "pdb": {
            "name": expected_name,
            "sha256": sha256(args.pdb),
            "size": os.path.getsize(args.pdb),
            "guid": idr["guid_hex"],
            "age": idr["age"],
            "codeview_guid": cv["guid_hex"],
            "codeview_age": cv["age"],
            "guid_match": guid_match,
            "age_match": age_match,
            "complete_identity_match": guid_match and age_match,
            "recorded_pdb_name": cv["pdb_path"],
            "embedded_source_paths": source_paths,
        },
    }
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, ensure_ascii=False)
        f.write("\n")
    print(f"wrote {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
