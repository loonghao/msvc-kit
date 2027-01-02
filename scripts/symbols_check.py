#!/usr/bin/env python3
"""Fail-closed verification that a Windows MSVC EXE has a matching detached PDB.

Standard library only. This script is both the audit instrument and the CI
assertion the release job runs before publishing symbols. It parses the EXE's
CodeView (RSDS) record and the PDB MSF container directly: no compiler, DIA,
LLVM tools or third-party Python packages are required for the mandatory gate.

Usage:

    python scripts/symbols_check.py --exe <path> [--pdb <path>] [--json <out>]

When --pdb is omitted, the PDB filename is taken from the EXE's RSDS record and
looked up beside the EXE. An explicit --pdb must still have the same basename.

Mandatory verification stages (all must succeed):

    1. Parse the PE and locate its RSDS CodeView record (GUID, Age, PDB name).
    2. Parse the PDB MSF container and locate its mandatory streams.
    3. Parse the PDB info stream (stream 1) identity (GUID, Age).
    4. Verify GUID and Age both match the EXE's RSDS record.
    5. Parse the TPI stream (stream 2) header and record sequence.
    6. Verify the TPI record count meets --min-tpi-records.
    7. Parse the DBI stream header and ModInfo/FileInfo substreams.
    8. Require at least one valid module with an associated symbol stream.
    9. Require at least one procedure/function symbol.
    10. Require valid C13 source-line subsections.
    11. Require at least one function-to-source-line mapping.
    12. Require at least one mapping into the checked-out msvc-kit ``src/``
        subtree (when --source-root is supplied). Files outside ``src/`` --
        tests, examples, benches, a root-level build.rs, dependency or
        standard-library sources -- never satisfy this gate.
    13. Return success.

Any failure in a mandatory stage returns a non-zero exit code and writes a
verdict into the JSON report. Supplementary diagnostics (source path scan,
file size warnings) are optional: their failures produce warnings and never
erase a successful mandatory result or bypass a mandatory check.

Verdicts (exit codes):
    0  ok                     -- all mandatory verification passed
    1  input/malformed        -- missing/unreadable input, malformed PE/MSF/PDB
    2  identity_mismatch      -- GUID and/or Age do not match
    3  insufficient_symbols   -- TPI record count below configured minimum
    4  pdb_name_mismatch      -- staged PDB basename does not match RSDS record
    5  invalid_dbi            -- DBI stream absent/malformed or no valid modules
    6  no_function_symbols    -- no procedure symbols found
    7  no_source_lines        -- no C13 line info or function/line mapping
    8  no_project_mapping     -- no verified mapping into the project source tree

Do not use file size or source-path count as a fallback for mandatory identity
verification. Run with `python -I` when the file sits in an untrusted directory.
"""

from __future__ import annotations

import argparse
import json
import ntpath
import os
import struct
import sys

DEBUG_TYPE_CODEVIEW = 2
CV_SIGNATURE_RSDS = b"RSDS"
MSF7_SIGNATURE = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
SOURCE_EXTS = (b".rs", b".cpp", b".cc", b".cxx", b".hpp", b".h")
SOURCE_FILE_SUFFIXES = (".rs", ".c", ".cc", ".cpp", ".cxx", ".h", ".hpp")

# PDB identity and stream layout constants.
PDB_INFO_STREAM = 1
TPI_STREAM = 2
DBI_STREAM = 3
TPI_HEADER_MIN = 56
TPI_RECORD_MAX = 0xFFFF           # 0xFFFF is a deleted record marker in MSF.
MAX_RECORD_BYTES = 64 * 1024 * 1024  # Guard runaway/malformed stream sizes.
MAX_TOTAL_STREAM_BYTES = 2 * 1024 * 1024 * 1024  # Guard aggregate stream-directory sizes.
MAX_SOURCE_PATH_BYTES = 256 * 1024 * 1024  # Optional scan reads at most 256 MiB.

EXIT_INPUT = 1
EXIT_IDENTITY = 2
EXIT_STUB = 3
EXIT_PDB_NAME = 4
EXIT_DBI = 5
EXIT_NO_FUNCTIONS = 6
EXIT_NO_LINES = 7
EXIT_NO_PROJECT_MAPPING = 8


class SymbolCheckError(Exception):
    """A mandatory verification stage failed; message is the failure reason."""


def _rva_to_off(rva, sections):
    for (vaddr, vsize, rawptr, rawsize) in sections:
        if vaddr <= rva < vaddr + max(vsize, rawsize):
            return rawptr + (rva - vaddr)
    return None


def read_pe_codeview(exe_path):
    """Return {'codeview': None | {guid_bytes, guid_hex, age, pdb_path}, ...}.

    Raises ValueError on any malformed PE or missing/unmappable debug directory.
    """
    with open(exe_path, "rb") as f:
        data = f.read()
    if data[:2] != b"MZ":
        raise ValueError("not MZ")
    if len(data) < 0x40:
        raise ValueError("DOS header truncated")
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if data[e_lfanew:e_lfanew + 4] != b"PE\0\0":
        raise ValueError("not PE")
    coff = e_lfanew + 4
    if len(data) < coff + 20:
        raise ValueError("COFF header truncated")
    nsec = struct.unpack_from("<H", data, coff + 2)[0]
    size_opt = struct.unpack_from("<H", data, coff + 16)[0]
    opt = coff + 20
    if len(data) < opt + size_opt:
        raise ValueError("optional header truncated")
    pe32plus = struct.unpack_from("<H", data, opt)[0] == 0x20B
    dd_off = opt + (112 if pe32plus else 92)
    dbg_rva, dbg_size = struct.unpack_from("<II", data, dd_off + 6 * 8)
    sec_off = opt + size_opt
    if len(data) < sec_off + nsec * 40:
        raise ValueError("section table truncated")
    sections = []
    for i in range(nsec):
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, sec_off + i * 40 + 8)
        sections.append((vaddr, vsize, rawptr, rawsize))
    out = {"codeview": None, "entry_count": 0, "entries": []}
    if dbg_rva == 0 or dbg_size == 0:
        return out
    if dbg_size % 28 != 0:
        raise ValueError("debug directory size is not a multiple of 28")
    base = _rva_to_off(dbg_rva, sections)
    if base is None:
        raise ValueError("debug directory RVA is not in a section")
    out["entry_count"] = dbg_size // 28
    for i in range(out["entry_count"]):
        o = base + i * 28
        (_, _, _, _, dtype, dsize, drva) = struct.unpack_from("<IIHHIII", data, o)
        dp = _rva_to_off(drva, sections)
        out["entries"].append({"type": dtype, "size": dsize, "rva": drva, "off": dp})
        if dtype != DEBUG_TYPE_CODEVIEW or dp is None:
            continue
        if dsize < 24 or dp + 4 > len(data) or data[dp:dp + 4] != CV_SIGNATURE_RSDS:
            continue
        if dp + min(dsize, 24) > len(data):
            raise ValueError("truncated CodeView RSDS record")
        guid = data[dp + 4:dp + 20]
        age = struct.unpack_from("<I", data, dp + 20)[0]
        tail = data[dp + 24:dp + dsize]
        path = tail.split(b"\x00", 1)[0].decode("utf-8", "replace")
        out["codeview"] = {
            "guid_bytes": guid,
            "guid_hex": guid.hex().upper(),
            "age": age,
            "pdb_path": path,
        }
    return out


def _read(pdb_path, off, n):
    if n < 0:
        raise ValueError("negative read length")
    with open(pdb_path, "rb") as f:
        f.seek(off)
        data = f.read(n)
    if len(data) != n:
        raise ValueError(f"truncated PDB at offset {off}: wanted {n}, got {len(data)}")
    return data


def resolve_streams(pdb_path):
    """Return (page_size, streams, num_pages); streams = [(size, [page,...])].

    Handles MSF 7.00 (inline page map at superblock offset 56) and Big-MSF 7.10
    (page map lives on the page at BlockMapAddr, superblock offset 52).
    """
    sb = _read(pdb_path, 0, 4096)
    if sb[:len(MSF7_SIGNATURE)] != MSF7_SIGNATURE:
        raise ValueError("not a v7.00 MSF PDB header")
    page_size = struct.unpack_from("<I", sb, 32)[0]
    num_pages = struct.unpack_from("<I", sb, 40)[0]
    dir_bytes = struct.unpack_from("<I", sb, 44)[0]
    block_map_addr = struct.unpack_from("<I", sb, 52)[0]
    if page_size < 512 or page_size > 1 << 20 or page_size & (page_size - 1):
        raise ValueError(f"invalid PDB page size {page_size}")
    if dir_bytes > MAX_TOTAL_STREAM_BYTES or num_pages > MAX_TOTAL_STREAM_BYTES // page_size:
        raise ValueError("implausible PDB directory/page count")
    n_dir_pages = (dir_bytes + page_size - 1) // page_size
    if n_dir_pages == 0:
        raise ValueError("empty PDB directory")
    if block_map_addr:
        idxpage = _read(pdb_path, block_map_addr * page_size, page_size)
        if n_dir_pages * 4 > page_size:
            raise ValueError("PDB block map exceeds one page")
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", idxpage, 0))
    else:
        if 56 + n_dir_pages * 4 > page_size:
            raise ValueError("PDB inline directory map exceeds superblock")
        page_map = list(struct.unpack_from(f"<{n_dir_pages}I", sb, 56))
    dir_data = bytearray()
    for p in page_map:
        dir_data += _read(pdb_path, p * page_size, page_size)
    dir_data = bytes(dir_data[:dir_bytes])
    off = 0
    if len(dir_data) < 4:
        raise ValueError("truncated PDB stream directory")
    num_streams = struct.unpack_from("<I", dir_data, off)[0]
    off += 4
    if num_streams > MAX_RECORD_BYTES // 4:
        raise ValueError("implausible PDB stream count")
    if off + 4 * num_streams > len(dir_data):
        raise ValueError("truncated PDB stream sizes")
    sizes = list(struct.unpack_from(f"<{num_streams}I", dir_data, off))
    off += 4 * num_streams
    streams = []
    for i in range(num_streams):
        size = sizes[i]
        if size in (0, 0xFFFFFFFF):
            streams.append((0, []))
            continue
        if size > MAX_RECORD_BYTES:
            raise ValueError(f"stream {i} implausibly large ({size} bytes)")
        n_pages = (size + page_size - 1) // page_size
        if off + 4 * n_pages > len(dir_data):
            raise ValueError(f"truncated page list for stream {i}")
        pages = list(struct.unpack_from(f"<{n_pages}I", dir_data, off))
        off += 4 * n_pages
        streams.append((size, pages))
    return page_size, streams, num_pages


def require_stream(streams, index, name):
    if index >= len(streams):
        raise ValueError(f"missing mandatory PDB stream {index} ({name})")
    size, pages = streams[index]
    if size == 0 or not pages:
        raise ValueError(f"empty mandatory PDB stream {index} ({name})")
    return size, pages


def _stream_bytes(pdb_path, page_size, stream):
    size, pages = stream
    if size == 0 or not pages:
        return b""
    out = bytearray()
    for p in pages:
        out += _read(pdb_path, p * page_size, page_size)
    return bytes(out[:size])


def read_pdb_guid_age(pdb_path, streams=None, page_size=None):
    """Parse PDB info stream (1): version, signature, age, GUID (u32+u32+u32+16B)."""
    if streams is None or page_size is None:
        page_size, streams, _ = resolve_streams(pdb_path)
    require_stream(streams, PDB_INFO_STREAM, "PDB info")
    pdb_bytes = _stream_bytes(pdb_path, page_size, streams[PDB_INFO_STREAM])
    if len(pdb_bytes) < 28:
        raise ValueError("PDB info stream too short")
    sig = struct.unpack_from("<I", pdb_bytes, 4)[0]
    age = struct.unpack_from("<I", pdb_bytes, 8)[0]
    guid = pdb_bytes[12:28]
    return {"signature": sig, "age": age, "guid_bytes": guid,
            "guid_hex": guid.hex().upper(), "stream_count": len(streams)}


def count_records(buf):
    """Count MSF substream records: each has a u16 little-endian length prefix.

    The count stops at the first zero terminator. A malformed record whose
    length runs past the buffer raises ValueError instead of being silently
    accepted; this is required for the mandatory TPI gate.
    """
    n = 0
    p = 0
    while p + 2 <= len(buf):
        reclen = struct.unpack_from("<H", buf, p)[0]
        if reclen == 0:
            return n
        if reclen == TPI_RECORD_MAX:
            # MSF deleted-record marker: a 4-byte record with no payload.
            # rustc/MSVC TPI streams use it before the final terminator.
            p += 4
            n += 1
            continue
        if reclen > 2 and p + 2 + reclen > len(buf):
            raise ValueError(f"record at offset {p} runs past stream end")
        p += 2 + reclen
        n += 1
        if n > MAX_RECORD_BYTES // 2:
            raise ValueError("implausible record count")
    # Real MSF substreams generated by rustc fill the final page with zeros;
    # the zero terminator may be omitted when the last record ends exactly at
    # the declared stream length. That is a valid, complete record sequence.
    if p == len(buf):
        return n
    raise ValueError("record sequence is missing a zero terminator")


def tpi_record_count(pdb_path, streams=None, page_size=None):
    """Mandatory TPI (type-info stream 2) header + record sequence parse."""
    if streams is None or page_size is None:
        page_size, streams, _ = resolve_streams(pdb_path)
    _, pages = require_stream(streams, TPI_STREAM, "TPI")
    tpi_bytes = _stream_bytes(pdb_path, page_size, (sum(s for s, _ in [streams[TPI_STREAM]]), pages))
    if len(tpi_bytes) < TPI_HEADER_MIN:
        raise ValueError(f"TPI stream shorter than {TPI_HEADER_MIN}-byte header")
    header_size = struct.unpack_from("<I", tpi_bytes, 4)[0]
    if header_size < TPI_HEADER_MIN or header_size > len(tpi_bytes):
        raise ValueError(f"invalid TPI header size {header_size}")
    return count_records(tpi_bytes[header_size:])


PROC_SYMBOL_KINDS = frozenset({0x1110, 0x110F, 0x1147, 0x1146, 0x1155, 0x1156})


def _iter_sym_records(buf, start=0, end=None):
    """Yield (offset, kind, payload) for CodeView symbol records."""
    if end is None:
        end = len(buf)
    p = start
    while p + 4 <= end:
        reclen = struct.unpack_from("<H", buf, p)[0]
        if reclen < 2 or p + 2 + reclen > end:
            return
        kind = struct.unpack_from("<H", buf, p + 2)[0]
        yield p, kind, buf[p + 2:p + 2 + reclen]
        p += 2 + reclen


def _cstr(payload, off):
    if off < 0 or off >= len(payload):
        return ""
    nul = payload.find(bytes([0]), off)
    if nul < 0:
        nul = len(payload)
    return payload[off:nul].decode("utf-8", "replace")


def _parse_proc_symbol(payload):
    """PROCSYM32 body: 8×u32, u16 segment, u8 flags, NUL-terminated name."""
    if len(payload) < 2 + 8 * 4 + 2 + 1:
        return None
    body = payload[2:]
    (_, _, _, code_size, _, _, function_type, code_offset) = struct.unpack_from("<8I", body, 0)
    segment = struct.unpack_from("<H", body, 32)[0]
    return {
        "name": _cstr(body, 35),
        "code_offset": code_offset,
        "segment": segment,
        "code_size": code_size,
        "function_type_index": function_type,
    }


def _dbi_header(dbi_bytes):
    """Parse the 64-byte PDB 7.00 DbiStreamHeader (LLVM RawTypes.h).

    Offsets: global/public/sym-record stream indices at 12/16/20 (u16);
    ModiSubstreamSize, SecContrSubstreamSize, SectionMapSize and FileInfoSize
    are *byte counts* at 24/28/32/36. Module records live in the DBI stream's
    own ModInfo substream starting at offset 64, not in a separate MSF stream.
    """
    if len(dbi_bytes) < 64:
        raise ValueError("DBI stream too short")
    signature = struct.unpack_from("<i", dbi_bytes, 0)[0]
    if signature != -1:
        raise ValueError(f"unexpected DBI version signature {signature}")
    version = struct.unpack_from("<I", dbi_bytes, 4)[0]
    if version < 19990903:
        raise ValueError(f"unsupported DBI version header {version}")
    sizes = struct.unpack_from("<4i", dbi_bytes, 24)
    if any(size < 0 for size in sizes):
        raise ValueError("negative DBI substream size")
    total = 64 + sum(sizes)
    if total > len(dbi_bytes):
        raise ValueError(f"DBI substream sizes {sizes} exceed stream length {len(dbi_bytes)}")
    return {
        "version": version,
        "global_stream": struct.unpack_from("<H", dbi_bytes, 12)[0],
        "public_stream": struct.unpack_from("<H", dbi_bytes, 16)[0],
        "sym_stream": struct.unpack_from("<H", dbi_bytes, 20)[0],
        "modi_size": sizes[0],
        "seccontr_size": sizes[1],
        "section_map_size": sizes[2],
        "file_info_size": sizes[3],
    }


def _parse_modinfo(dbi_bytes, header):
    """Parse variable-length MODI entries from the DBI ModInfo substream.

    Record length follows LLVM DbiModuleDescriptor::getRecordLength():
    ``alignTo(sizeof(ModuleInfoHeader) + len(module_name)+1 + len(obj_name)+1, 4)``
    where alignment is relative to the record start, not the absolute stream
    offset. Getting this wrong silently misreads every following module.

    Raises ValueError on a malformed/truncated record sequence so a broken DBI
    stream cannot degrade into zero modules and an OK verdict.
    """
    start = 64
    size = header["modi_size"]
    end = start + size
    if end > len(dbi_bytes):
        raise ValueError(f"DBI ModInfo substream {end} exceeds stream length {len(dbi_bytes)}")
    if size == 0:
        raise ValueError("DBI ModInfo substream is empty")
    modules = []
    p = start
    while p < end:
        if p + 64 > end:
            raise ValueError(f"truncated MODI record header at DBI offset {p}")
        module_sym_stream = struct.unpack_from("<H", dbi_bytes, p + 34)[0]
        sym_bytes, c11_bytes, c13_bytes = struct.unpack_from("<III", dbi_bytes, p + 36)
        q = p + 64
        nul1 = dbi_bytes.find(b"\x00", q, end)
        if nul1 < 0:
            raise ValueError(f"unterminated MODI module name at DBI offset {q}")
        nul2 = dbi_bytes.find(b"\x00", nul1 + 1, end)
        if nul2 < 0:
            raise ValueError(f"unterminated MODI object name at DBI offset {nul1 + 1}")
        name = dbi_bytes[q:nul1].decode("utf-8", "replace")
        record_len = (nul2 + 1 - p + 3) & ~3  # relative to this record's start
        aligned_end_abs = p + record_len
        if aligned_end_abs > end:
            # Real rustc/MSVC PDBs may omit the final record's trailing padding
            # from the declared substream size; allow up to 4 bytes of that.
            if aligned_end_abs - end > 4 or aligned_end_abs > len(dbi_bytes):
                raise ValueError(f"MODI record at DBI offset {p} overruns ModInfo substream")
            aligned_end = True
        else:
            aligned_end = False
        modules.append({
            "name": name,
            "module_sym_stream": module_sym_stream,
            "sym_bytes": sym_bytes,
            "c11_bytes": c11_bytes,
            "c13_bytes": c13_bytes,
        })
        if aligned_end:
            break
        p = aligned_end_abs
    return modules


def _parse_file_info_names(dbi_bytes, header):
    """Return per-module source-file name lists from the DBI FileInfo substream.

    Raises ValueError on malformed structures; source index validation is
    performed against the returned lists by the mandatory content validator.
    """
    start = 64 + header["modi_size"] + header["seccontr_size"] + header["section_map_size"]
    end = start + header["file_info_size"]
    if start + 4 > end or end > len(dbi_bytes):
        raise ValueError("DBI FileInfo substream is truncated")
    num_modules = struct.unpack_from("<H", dbi_bytes, start)[0]
    num_files = struct.unpack_from("<H", dbi_bytes, start + 2)[0]
    # LLVM DBI FileInfo layout: u16 module count, u16 source-file count,
    # num_modules × u16 (last file index per module, cumulative),
    # num_modules × u16 (file count per module), then
    # sum(file counts) × u32 (byte offsets into the trailing name table).
    counts_off = start + 4 + 2 * num_modules
    if counts_off + 2 * num_modules > end:
        raise ValueError("DBI FileInfo module counts are truncated")
    counts = struct.unpack_from(f"<{num_modules}H", dbi_bytes, counts_off)
    offs_off = counts_off + 2 * num_modules
    total = sum(counts)
    if total != num_files or offs_off + 4 * total > end:
        raise ValueError(f"DBI FileInfo file count mismatch: header={num_files}, counts={total}")
    offsets = struct.unpack_from(f"<{total}I", dbi_bytes, offs_off)
    names_start = offs_off + 4 * total
    names = []
    for idx, off in enumerate(offsets):
        np = names_start + off
        if np >= end:
            raise ValueError(f"DBI FileInfo name offset {off} (index {idx}) is out of range")
        nul = dbi_bytes.find(b"\x00", np, end)
        if nul < 0:
            raise ValueError(f"DBI FileInfo name at offset {off} (index {idx}) is unterminated")
        names.append(dbi_bytes[np:nul].decode("utf-8", "replace"))
    # FileInfo names are a mandatory DBI structure check; C13 line records
    # resolve filenames through the checksum subsection instead (see below).
    return names


C13_SIGNATURE = b"\xfe\xef\xfe\xef"


def _find_string_table_stream(pdb_path, page_size, streams):
    """Locate the C13 global string-table stream by its signature and size."""
    for index, (size, _pages) in enumerate(streams):
        if size < 12 or size > MAX_RECORD_BYTES:
            continue
        try:
            data = _stream_bytes(pdb_path, page_size, streams[index])
        except (OSError, ValueError):
            continue
        if data[:4] != C13_SIGNATURE or struct.unpack_from("<I", data, 4)[0] != 1:
            continue
        declared = struct.unpack_from("<I", data, 8)[0]
        if 4 <= declared <= size - 12:
            return data
    raise ValueError("no valid C13 string-table stream found in PDB")


def _parse_checksums(data, start, size, string_table):
    """Map FileChecksum entry byte offsets (C13 name_index) to filenames.

    LLVM FileChecksumEntryHeader: u32 FileNameOffset, u8 ChecksumSize,
    u8 ChecksumKind; checksum bytes follow and the whole entry is 4-byte aligned.
    Filename offsets index the C13 string-table payload (after its 12-byte header).
    """
    end = start + size
    if start < 0 or size < 0 or end > len(data):
        raise ValueError(f"C13 FileChecksums range {start}+{size} exceeds module stream length {len(data)}")
    out = {}
    pos = start
    while pos + 6 <= end:
        name_off, checksum_size, _kind = struct.unpack_from("<IBB", data, pos)
        entry_len = (6 + checksum_size + 3) & ~3
        if pos + entry_len > end:
            raise ValueError(f"truncated C13 FileChecksum entry at offset {pos}")
        np = 12 + name_off
        if np < 12 or np >= len(string_table):
            raise ValueError(f"C13 FileChecksum filename offset {name_off} is out of range")
        nul = string_table.find(b"\x00", np)
        if nul < 0:
            raise ValueError(f"C13 FileChecksum filename at offset {name_off} is unterminated")
        out[pos - start] = string_table[np:nul].decode("utf-8", "replace")
        pos += entry_len
    return out


def _parse_c13_lines(data, start, size):
    """Parse C13 line subsections; return list of {segment, offset, name_index, entries}.

    Raises ValueError on invalid subsection boundaries or line counts instead of
    silently truncating, so a malformed C13 table cannot pass the mandatory gate.
    """
    end = start + size
    if start < 0 or size < 0 or end > len(data):
        raise ValueError(f"C13 line table range {start}+{size} exceeds module stream length {len(data)}")
    if size == 0:
        return []
    p = start
    blocks = []
    while p < end:
        if p + 8 > end:
            raise ValueError(f"truncated C13 subsection header at offset {p}")
        kind, length = struct.unpack_from("<II", data, p)
        sect_end = p + 8 + length
        if length == 0 or sect_end > end or length > 100_000_000:
            raise ValueError(f"invalid C13 subsection at offset {p}: kind={kind:#x} length={length}")
        body = p + 8
        if kind == 0xF2 and body + 12 <= sect_end:  # Lines subsection
            reloc_off, reloc_seg, flags, _ = struct.unpack_from("<IHII", data, body)
            q = body + 12
            while q < sect_end:
                if q + 12 > sect_end:
                    raise ValueError(f"truncated C13 line block at offset {q}")
                name_idx, num_lines, _ = struct.unpack_from("<III", data, q)
                q += 12
                line_bytes = num_lines * 8
                col_bytes = (num_lines * 4) if (flags & 1) else 0
                if num_lines > 1_000_000 or q + line_bytes + col_bytes > sect_end:
                    raise ValueError(f"invalid C13 line block at offset {q}: {num_lines} lines")
                entries = []
                for i in range(num_lines):
                    off, lf = struct.unpack_from("<II", data, q + i * 8)
                    entries.append((off, lf & 0x00FFFFFF))
                blocks.append({
                    "reloc_offset": reloc_off,
                    "reloc_segment": reloc_seg,
                    "name_index": name_idx,
                    "entries": entries,
                })
                q += line_bytes + col_bytes
        p = sect_end
    return blocks


def _split_source_path(path):
    """Split a CodeView source path into normalized path components.

    Accepts Windows absolute paths (``D:\\a\\repo\\src\\main.rs``), POSIX
    absolute paths (``/rustc/<hash>/library/core/src/lib.rs``), UNC paths and
    relative paths (``src/main.rs``). Both separators are accepted and the
    extended-length prefix is stripped.

    Returns ``{"drive": "d:", "rooted": bool, "components": [...]}`` with
    ``.`` components dropped and ``..`` resolved lexically, or ``None`` when
    the path is empty, contains control characters, is drive-relative
    (``C:src\\main.rs``), or traverses above its own root. Callers must treat
    ``None`` as "not a project source": accepting an ambiguous path is exactly
    how a dependency or external file could be mistaken for project code.
    """
    if not isinstance(path, str):
        return None
    value = path.strip()
    if not value or any(ord(c) < 0x20 for c in value):
        return None
    value = value.replace("/", "\\")
    if value.startswith("\\\\?\\UNC\\"):
        value = "\\\\" + value[len("\\\\?\\UNC\\"):]
    elif value.startswith("\\\\?\\"):
        value = value[len("\\\\?\\"):]
    drive = ""
    rooted = value.startswith("\\")
    if len(value) >= 2 and value[1] == ":" and value[0].isalpha():
        # "C:foo" is relative to the process working directory on drive C: it
        # has no defined meaning for a build artifact, so it is not accepted.
        if len(value) < 3 or value[2] != "\\":
            return None
        drive = value[0].lower() + ":"
        rooted = True
        value = value[2:]
    components = []
    for component in value.split("\\"):
        if not component or component == ".":
            continue
        if component == "..":
            if not components:
                # Traversal above the path's own root: reject instead of
                # silently dropping the component.
                return None
            components.pop()
            continue
        components.append(component)
    return {"drive": drive, "rooted": rooted, "components": components}


def _join_source_path(parsed):
    """Render a parsed path back to a normalized (not lower-cased) string."""
    prefix = parsed["drive"]
    if parsed["rooted"]:
        prefix += "\\"
    return prefix + "\\".join(parsed["components"])


def _within(child, parent):
    """True when real path *child* is inside *parent* (case-aware per OS)."""
    try:
        return os.path.commonpath(
            [os.path.normcase(child), os.path.normcase(parent)]
        ) == os.path.normcase(parent)
    except ValueError:
        # Different drives/roots: cannot be a subtree.
        return False


def _is_project_source(source, source_root):
    """Return True only when *source* is a source file under ``<root>/src``.

    The project-source gate accepts just the checkout's ``src/`` subtree: a
    mapping into ``tests/``, ``examples/``, ``benches/``, a root-level
    ``build.rs`` or any other file outside ``src/`` does not prove the shipped
    program carries usable debug information. Absolute standard-library,
    cargo-registry and arbitrary external paths are rejected by the same
    normalized component-boundary comparison, so a shared suffix such as
    ``src/lib.rs`` can never turn a dependency path into a project path.

    Relative CodeView paths are resolved against the checkout root. When the
    checkout exists on this machine the candidate is additionally resolved
    with ``os.path.realpath`` so a symlinked source file (or a symlinked
    ``src`` directory) cannot smuggle an external file into the accepted
    tree; a real path that escapes the project fails closed.
    """
    if not source_root:
        return False
    parsed = _split_source_path(source)
    root = _split_source_path(source_root)
    if parsed is None or root is None or not root["components"]:
        return False
    parts = parsed["components"]
    if not parts or not parts[-1].lower().endswith(SOURCE_FILE_SUFFIXES):
        return False
    root_parts = root["components"]
    if parsed["rooted"] or parsed["drive"]:
        # Absolute source: it must name the same root as the checkout, and the
        # comparison stays component-wise. A dependency path that merely ends
        # in "src/lib.rs" has a different root prefix and is rejected here.
        if parsed["drive"] != root["drive"] or parsed["rooted"] != root["rooted"]:
            return False
        full_parts = parts
    else:
        # Relative CodeView path (e.g. "src/main.rs"): relative to the root.
        full_parts = root_parts + parts
    depth = len(root_parts)
    if len(full_parts) < depth + 2:
        return False  # nothing below <root>/src
    if [part.lower() for part in full_parts[:depth]] != [part.lower() for part in root_parts]:
        return False
    if full_parts[depth].lower() != "src":
        return False
    return _resolves_inside_project(source_root, parsed, parts)


def _resolves_inside_project(source_root, parsed, parts):
    """Reject a candidate whose real path (symlinks resolved) escapes src/.

    The lexical component check has already established that the normalized
    path points at ``<root>/src``. This second check only applies when the
    checkout exists on the verifying machine: a real path outside the real
    ``<root>/src`` means a symlink is standing in for project source, so the
    mapping is rejected. When the recorded path does not exist locally (for
    example a PDB produced on another runner) the lexical verdict stands.
    """
    try:
        real_root = os.path.realpath(source_root)
    except (OSError, ValueError):
        return False
    if not os.path.isdir(real_root):
        return True
    real_src = os.path.realpath(os.path.join(real_root, "src"))
    if not _within(real_src, real_root):
        return False
    if parsed["rooted"] or parsed["drive"]:
        candidate = _join_source_path({"drive": parsed["drive"],
                                       "rooted": parsed["rooted"],
                                       "components": parts})
    else:
        candidate = os.path.join(source_root, *parts)
    candidate = candidate.replace("\\", os.sep)
    try:
        if not os.path.exists(candidate):
            return True
        real_candidate = os.path.realpath(candidate)
    except (OSError, ValueError):
        return False
    return _within(real_candidate, real_src)


def validate_debug_content(pdb_path, source_root=None):
    """Mandatory DBI/module/function/C13/source-line verification.

    Returns a summary dict with verified counters and mappings. Raises
    ValueError on any malformed structure or missing mandatory content; the
    caller maps the failure reason to a non-zero verdict.
    """
    page_size, streams, _ = resolve_streams(pdb_path)
    if DBI_STREAM >= len(streams):
        raise ValueError("missing mandatory PDB DBI stream 3")
    dbi_size, dbi_pages = streams[DBI_STREAM]
    if dbi_size == 0 or not dbi_pages:
        raise ValueError("DBI stream 3 is empty")
    dbi_bytes = _stream_bytes(pdb_path, page_size, streams[DBI_STREAM])
    header = _dbi_header(dbi_bytes)
    modules = _parse_modinfo(dbi_bytes, header)
    if not modules:
        raise ValueError("DBI ModInfo substream contains no module records")
    _parse_file_info_names(dbi_bytes, header)  # structural validation of FileInfo
    string_table = _find_string_table_stream(pdb_path, page_size, streams)

    function_count = 0
    modules_with_symbols = 0
    c13_blocks = 0
    mappings = []
    sample_functions = []
    for index, module in enumerate(modules):
        stream_index = module["module_sym_stream"]
        if stream_index in (0, 0xFFFF):
            # MSVC emits import descriptors and C object modules that point at
            # stream 0 or have no stream. They carry no module symbol records;
            # the mandatory counters below still require real modules to exist.
            continue
        if stream_index >= len(streams):
            raise ValueError(
                f"module {index} ({module['name']!r}) has invalid symbol stream index {stream_index}"
            )
        stream_size, _pages = streams[stream_index]
        if stream_size == 0:
            raise ValueError(f"module {index} symbol stream {stream_index} is empty")
        needed = module["sym_bytes"] + module["c11_bytes"] + module["c13_bytes"]
        if needed > stream_size:
            raise ValueError(
                f"module {index} symbol/C13 byte counts {needed} exceed stream {stream_index} size {stream_size}"
            )
        data = _stream_bytes(pdb_path, page_size, streams[stream_index])
        sym_end = min(len(data), module["sym_bytes"])
        modules_with_symbols += 1
        procs = []
        for offset, kind, payload in _iter_sym_records(data, 4, sym_end):
            if kind not in PROC_SYMBOL_KINDS:
                continue
            proc = _parse_proc_symbol(payload)
            if proc is None or not proc["name"]:
                raise ValueError(f"invalid procedure symbol record at module {index}, offset {offset}")
            function_count += 1
            procs.append(proc)
            if len(sample_functions) < 32 and proc["name"] not in [s["name"] for s in sample_functions]:
                sample_functions.append(proc)
        if module["c13_bytes"] == 0 or not procs:
            continue
        c13_start = module["sym_bytes"] + module["c11_bytes"]
        c13_end = c13_start + module["c13_bytes"]
        # Locate the C13 FileChecksums subsection (kind 0xF4) in this module.
        checksums = {}
        pos = c13_start
        while pos + 8 <= c13_end:
            kind, length = struct.unpack_from("<II", data, pos)
            sect_end = pos + 8 + length
            if length == 0 or sect_end > c13_end:
                raise ValueError(f"invalid C13 subsection at module {index} offset {pos}")
            if kind == 0xF4:
                checksums = _parse_checksums(data, pos + 8, length, string_table)
            pos = sect_end
        blocks = _parse_c13_lines(data, c13_start, module["c13_bytes"])
        c13_blocks += len(blocks)
        for block in blocks:
            if not block["entries"]:
                continue
            name_idx = block["name_index"]
            if name_idx not in checksums:
                raise ValueError(
                    f"module {index} C13 name index {name_idx} has no FileChecksum entry"
                )
            source = checksums[name_idx]
            if not source:
                raise ValueError(f"module {index} C13 name index {name_idx} has no filename")
            for proc in procs:
                # A line block is attached to a procedure only when its relocation
                # segment/offset matches the PROCSYM32 code address exactly.
                if (block["reloc_segment"] != proc["segment"]
                        or block["reloc_offset"] != proc["code_offset"]):
                    continue
                mapping = {
                    "function": proc["name"],
                    "source": source,
                    "line": block["entries"][0][1],
                    "segment": proc["segment"],
                    "offset": proc["code_offset"],
                }
                mappings.append(mapping)
                break

    if modules_with_symbols == 0:
        raise ValueError("no module contains an associated symbol stream")
    if function_count == 0:
        raise ValueError("no valid procedure/function symbols found")
    if c13_blocks == 0:
        raise ValueError("no valid C13 source-line subsections found")
    if not mappings:
        raise ValueError("no function maps to a source file and line via C13 line records")

    project_mappings = [m for m in mappings if _is_project_source(m["source"], source_root)]
    return {
        "stream_count": len(streams),
        "dbi_size": dbi_size,
        "dbi_global_stream": header["global_stream"],
        "dbi_public_stream": header["public_stream"],
        "dbi_sym_stream": header["sym_stream"],
        "module_count": len(modules),
        "modules_with_symbols": modules_with_symbols,
        "function_symbols": function_count,
        "c13_line_blocks": c13_blocks,
        "verified_source_line_mappings": len(mappings),
        "verified_project_source_mappings": len(project_mappings),
        "sample_function_symbols": [s["name"] for s in sample_functions],
        "verified_source_line_mapping": mappings[0],
        "sample_project_source_mappings": project_mappings[:8],
    }


def count_records_diagnostic(pdb_path):
    """Compatibility wrapper: strict content validation used by legacy callers."""
    return validate_debug_content(pdb_path)


def scan_source_paths(pdb_path):
    """Optional format-agnostic count of embedded source-file path tokens."""
    size = min(os.path.getsize(pdb_path), MAX_SOURCE_PATH_BYTES)
    blob = _read(pdb_path, 0, size)
    tokens = []
    start = 0
    i = 0
    n = len(blob)
    while i < n:
        c = blob[i]
        if c < 0x20 or c == 0x7F:
            if i > start:
                tokens.append(blob[start:i])
            start = i + 1
        i += 1
    if start < n:
        tokens.append(blob[start:n])
    hits = set()
    for tok in tokens:
        if len(tok) < 5:
            continue
        if tok.endswith(SOURCE_EXTS) and (b"\\" in tok or b"/" in tok):
            hits.add(tok.decode("latin1"))
    return sorted(hits)


def _safe_pdb_basename(recorded_path):
    """Normalize a recorded PDB path safely and return only its basename.

    Rejects empty names, absolute/drive paths, traversal components and path
    characters that could turn a staged filename into an archive path escape.
    """
    if not isinstance(recorded_path, str) or not recorded_path.strip():
        raise ValueError("RSDS record has an empty PDB filename")
    path = recorded_path.strip()
    if "\x00" in path or any(ord(c) < 0x20 for c in path):
        raise ValueError("RSDS PDB filename contains control characters")
    normalized = path.replace("/", "\\")
    components = [part for part in normalized.split("\\") if part]
    if not components or any(part in (".", "..") for part in components):
        raise ValueError("RSDS PDB path contains an invalid or traversal component")
    if ':' in path or '\\' in path or '/' in path:
        # Accept directory components from the compiler's recorded absolute path,
        # but normalize with Windows semantics and keep only the final name.
        path = ntpath.basename(normalized)
    if not path or path in (".", ".."):
        raise ValueError("RSDS PDB filename has no basename")
    if any(ord(c) < 0x20 or c in '<>:"|?*' for c in path):
        raise ValueError("RSDS PDB filename contains invalid characters")
    if len(path) > 255:
        raise ValueError("RSDS PDB filename is too long")
    return path


def resolve_pdb_path(exe_path, cv, explicit):
    """Return (pdb_path, recorded_basename) after validating RSDS name safety."""
    recorded = _safe_pdb_basename(cv["pdb_path"])
    exe_dir = os.path.dirname(os.path.abspath(exe_path))
    if explicit is None:
        return os.path.join(exe_dir, recorded), recorded
    # Normalize both separators with ntpath: the RSDS path is Windows-native,
    # but the verifier/manifest also run on Linux CI, where os.path.basename
    # would treat a backslash as an ordinary character.
    staged = ntpath.basename(explicit.replace("/", "\\"))
    if staged != recorded:
        raise ValueError(f"staged PDB filename {staged!r} != RSDS-recorded {recorded!r}")
    return explicit, recorded


def _write(path, report):
    if path:
        with open(path, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, ensure_ascii=False)
            f.write("\n")


def _fail(report, json_path, verdict, message, code):
    # Print to STDOUT: pwsh with $ErrorActionPreference='Stop' can escalate
    # native stderr into a terminating ErrorRecord before exit code is checked.
    print(f"\nFAIL[{verdict}]: {message}")
    report["verdict"] = verdict
    report["message"] = message
    _write(json_path, report)
    return code, report


def verify(exe_path, explicit_pdb=None, json_path=None, min_tpi_records=5000,
           min_pdb_bytes=100_000, min_source_paths=20, source_root=None):
    """Run all mandatory stages; return (exit_code, report). Never raises."""
    report = {"exe": exe_path}
    if not os.path.exists(exe_path):
        return _fail(report, json_path, "exe_missing", f"EXE not found: {exe_path}", EXIT_INPUT)

    # Stage 1: PE / RSDS.
    try:
        pe = read_pe_codeview(exe_path)
    except (OSError, ValueError, struct.error) as e:
        return _fail(report, json_path, "exe_unreadable", f"PE parse failed: {e}", EXIT_INPUT)
    report["exe_size"] = os.path.getsize(exe_path)
    report["pe_sections"] = len([e for e in pe["entries"]])
    cv = pe["codeview"]
    if cv is None:
        return _fail(report, json_path, "no_codeview",
                     "EXE has no CodeView RSDS record; no PDB is referenced.", EXIT_INPUT)
    report["exe_identity"] = {"guid": cv["guid_hex"], "age": cv["age"], "pdb": cv["pdb_path"]}
    print(f"EXE CodeView: GUID={cv['guid_hex']} Age={cv['age']} PDB={cv['pdb_path']!r}")

    # RSDS filename validation is mandatory: no assumed fallback if invalid.
    try:
        pdb_path, recorded_basename = resolve_pdb_path(exe_path, cv, explicit_pdb)
    except ValueError as e:
        return _fail(report, json_path, "pdb_name_mismatch", str(e), EXIT_PDB_NAME)
    report["expected_pdb_name"] = recorded_basename
    if not os.path.exists(pdb_path):
        return _fail(report, json_path, "pdb_missing", f"PDB not found: {pdb_path}", EXIT_INPUT)
    report["pdb"] = pdb_path
    report["pdb_size"] = os.path.getsize(pdb_path)
    print(f"PDB {pdb_path}: {report['pdb_size']} bytes")

    # Stages 2-6: MSF, PDB info, GUID+Age identity, TPI count. All mandatory.
    try:
        page_size, streams, _ = resolve_streams(pdb_path)
        report["pdb_stream_count"] = len(streams)
        idrec = read_pdb_guid_age(pdb_path, streams=streams, page_size=page_size)
        report["pdb_identity"] = {"guid": idrec["guid_hex"], "age": idrec["age"]}
        print(f"PDB identity: GUID={idrec['guid_hex']} Age={idrec['age']}")

        guid_match = cv["guid_bytes"] == idrec["guid_bytes"]
        age_match = cv["age"] == idrec["age"]
        report["identity_match"] = {
            "guid_match": guid_match,
            "age_match": age_match,
            "complete_match": guid_match and age_match,
        }
        if not guid_match or not age_match:
            return _fail(
                report, json_path, "identity_mismatch",
                f"PDB identity mismatch: GUID match={guid_match}, Age match={age_match} "
                f"(EXE GUID={cv['guid_hex']} Age={cv['age']}; "
                f"PDB GUID={idrec['guid_hex']} Age={idrec['age']}).",
                EXIT_IDENTITY,
            )

        tpi_records = tpi_record_count(pdb_path, streams=streams, page_size=page_size)
        report["tpi_records"] = tpi_records
        print(f"PDB TPI (type-info) records: {tpi_records}")
        if tpi_records < min_tpi_records:
            return _fail(
                report, json_path, "insufficient_symbols",
                f"PDB has only {tpi_records} type-info (TPI) records "
                f"(< {min_tpi_records}). It cannot resolve functions or source locations.",
                EXIT_STUB,
            )
    except (OSError, ValueError, struct.error) as e:
        return _fail(report, json_path, "pdb_malformed",
                     f"mandatory PDB verification failed: {e}", EXIT_INPUT)

    # Stages 7-12: mandatory DBI/module/function/C13/source-line verification.
    # Any exception here is a hard failure; diagnostics never override it.
    if source_root is None:
        source_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    report["source_root"] = source_root
    try:
        diag = validate_debug_content(pdb_path, source_root=source_root)
        report["diagnostic"] = diag
        report["module_count"] = diag["module_count"]
        report["modules_with_symbols"] = diag["modules_with_symbols"]
        report["function_symbols"] = diag["function_symbols"]
        report["verified_source_line_mappings"] = diag["verified_source_line_mappings"]
        report["verified_project_source_mappings"] = diag["verified_project_source_mappings"]
        print(
            f"[mandatory debug content] modules={diag['module_count']} "
            f"with_symbols={diag['modules_with_symbols']} "
            f"functions={diag['function_symbols']} "
            f"mappings={diag['verified_source_line_mappings']} "
            f"project_mappings={diag['verified_project_source_mappings']}"
        )
    except Exception as e:  # noqa: BLE001 - mandatory stage: any failure is fail-closed
        message = str(e)
        if "project" in message.lower():
            verdict, code = "no_project_mapping", EXIT_NO_PROJECT_MAPPING
        elif "function" in message.lower() or "procedure" in message.lower():
            verdict, code = "no_function_symbols", EXIT_NO_FUNCTIONS
        elif "c13" in message.lower() or "line" in message.lower() or "mapping" in message.lower():
            verdict, code = "no_source_lines", EXIT_NO_LINES
        else:
            verdict, code = "invalid_dbi", EXIT_DBI
        return _fail(report, json_path, verdict, f"mandatory debug content verification failed: {message}", code)

    if diag["verified_project_source_mappings"] == 0:
        return _fail(
            report, json_path, "no_project_mapping",
            "no verified C13 function/source-line mapping belongs to the "
            f"checked-out msvc-kit src/ tree under {source_root!r}",
            EXIT_NO_PROJECT_MAPPING,
        )

    # Optional supplementary diagnostics: never erase the mandatory verdict.
    try:
        src_paths = scan_source_paths(pdb_path)
        report["source_path_tokens"] = len(src_paths)
        report["sample_source_paths"] = src_paths[:20]
        print(f"PDB distinct embedded source-file paths: {len(src_paths)}")
        if len(src_paths) < min_source_paths:
            report.setdefault("warnings", []).append(
                f"only {len(src_paths)} embedded source paths; verify manually"
            )
    except (OSError, ValueError) as e:
        report.setdefault("warnings", []).append(f"source path diagnostic failed: {e}")
    if report["pdb_size"] < min_pdb_bytes:
        report.setdefault("warnings", []).append(
            f"PDB size {report['pdb_size']} < {min_pdb_bytes}"
        )

    print("\nOK: EXE/PDB identity, DBI modules, function symbols, C13 source lines "
          "and msvc-kit project source mappings all verified.")
    report["verdict"] = "ok"
    _write(json_path, report)
    return 0, report


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--self-test", action="store_true",
                    help="Run built-in counter sanity checks and exit")
    ap.add_argument("--exe", required=False, help="Path to the Release EXE")
    ap.add_argument("--pdb", default=None, help="PDB path; auto-resolved if omitted")
    ap.add_argument("--json", default=None, help="Write a JSON report to this path")
    ap.add_argument("--min-pdb-bytes", type=int, default=100_000,
                    help="PDB below this size only gets a warning (default 100000)")
    ap.add_argument("--min-source-paths", type=int, default=20,
                    help="Fewer distinct source paths only gets a warning (default 20)")
    ap.add_argument("--min-tpi-records", type=int, default=5000,
                    help="Fewer TPI records => failure (default 5000)")
    ap.add_argument("--source-root", default=None,
                    help="Checked-out msvc-kit source root (CI passes GITHUB_WORKSPACE); "
                         "defaults to the repository containing this script")
    args = ap.parse_args(argv)
    if args.self_test:
        return _self_test()
    if not args.exe:
        ap.error("--exe is required unless --self-test is given")
    code, _ = verify(
        args.exe, explicit_pdb=args.pdb, json_path=args.json,
        min_tpi_records=args.min_tpi_records,
        min_pdb_bytes=args.min_pdb_bytes,
        min_source_paths=args.min_source_paths,
        source_root=args.source_root,
    )
    return code


def _self_test():
    """Verify the record counter distinguishes a stub from a real sequence."""
    assert count_records(b"\x00\x00") == 0
    recs = struct.pack("<H", 2) + struct.pack("<H", 0x1234)
    recs += struct.pack("<H", 4) + struct.pack("<H", 0x5678) + b"\x00\x00"
    recs += b"\x00\x00"
    assert count_records(recs) == 2
    assert count_records(b"\x00" * 56) == 0
    for malformed in (b"\x08\x00\x01", b"\xff\xff\x00", b"\x04\x00ab"):
        try:
            count_records(malformed)
        except ValueError:
            pass
        else:
            raise AssertionError(f"malformed record accepted: {malformed!r}")
    print("symbols_check self-test: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
