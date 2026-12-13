#!/usr/bin/env python3
"""Unit tests for scripts/symbols_check.py and scripts/symbols_manifest.py.

Run via `python3 -m unittest discover -s scripts -p "test_*.py"` (the same
command CI's test-scripts job uses). No MSVC or Windows required: minimal PE,
MSF 7.00 PDB, DBI, module symbol and C13 line fixtures are synthesized in temp
files to exercise the real mandatory verification entry point deterministically.

The fixtures model the structures emitted by rustc/MSVC: a module symbol
stream whose C13 FileChecksums (0xF4) subsection maps a name offset from the
global C13 string-table stream, and a Lines (0xF2) subsection whose relocation
segment/offset matches a PROCSYM32 record.
"""

import json
import os
import struct
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import symbols_check  # noqa: E402
import symbols_manifest  # noqa: E402


GUID_A = bytes.fromhex("00112233445566778899AABBCCDDEEFF")
GUID_B = bytes.fromhex("FFEEDDCCBBAA99887766554433221100")

# A project source path as rustc records it on a Windows CI runner.
PROJECT_PATH = "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\main.rs"
PROJECT_ROOT = "D:\\a\\msvc-kit-rs\\msvc-kit-rs"
DEPENDENCY_PATH = "C:\\Users\\runneradmin\\.cargo\\registry\\src\\some-crate-1.0\\src\\lib.rs"

# Symbol / CodeView constants used by the fixtures.
PROC_SYM = 0x1110
C13_LINES = 0xF2
C13_CHECKSUMS = 0xF4
SEG = 1
CODE_OFFSET = 0x1000


def _make_msf(streams, page_size=4096):
    """Build a minimal MSF 7.00 file with the given list of byte strings."""
    page = 1
    stream_pages = []
    for s in streams:
        n = (len(s) + page_size - 1) // page_size
        stream_pages.append(list(range(page, page + n)) if n else [])
        page += n
    dir_data = struct.pack("<I", len(streams))
    dir_data += b"".join(struct.pack("<I", len(s) if s else 0xFFFFFFFF) for s in streams)
    for pages in stream_pages:
        dir_data += b"".join(struct.pack("<I", p) for p in pages)
    padding = (-len(dir_data)) % page_size
    dir_data += b"\x00" * padding
    n_dir = len(dir_data) // page_size
    dir_pages = list(range(page, page + n_dir))

    superblock = bytearray(page_size)
    sig = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\x00\x00\x00"
    superblock[0:len(sig)] = sig
    struct.pack_into("<I", superblock, 32, page_size)
    struct.pack_into("<I", superblock, 36, 1)
    struct.pack_into("<I", superblock, 40, page + n_dir)
    struct.pack_into("<I", superblock, 44, len(dir_data))
    struct.pack_into("<I", superblock, 52, 0)
    for i, p in enumerate(dir_pages):
        struct.pack_into("<I", superblock, 56 + 4 * i, p)

    out = bytearray(superblock)
    for s in streams:
        if s:
            out += s + b"\x00" * ((-len(s)) % page_size)
    out += dir_data
    return bytes(out)


def _pdb_info(guid, age):
    return struct.pack("<III", 20000404, 0x12345678, age) + guid


def _tpi(records):
    header = struct.pack("<II", 20040203, 56) + b"\x00" * 48
    body = b""
    for i in range(records):
        body += struct.pack("<HHI", 6, 0x1001, i)
    return header + body + b"\x00\x00"


def _malformed_tpi():
    header = struct.pack("<II", 20040203, 56) + b"\x00" * 48
    return header + struct.pack("<H", 32) + b"\x00\x01"


def _string_table_stream(paths):
    """C13 global string table: signature, version, byte size, NUL strings."""
    payload = bytearray()
    offsets = {}
    for path in paths:
        offsets[path] = len(payload)
        payload += path.encode("utf-8") + b"\x00"
    header = symbols_check.C13_SIGNATURE + struct.pack("<II", 1, len(payload))
    return bytes(header) + bytes(payload), offsets


def _c13_checksums(name_offset):
    """0xF4 FileChecksums subsection with one checksum entry at offset 0."""
    entry = struct.pack("<IBB", name_offset, 0, 0)  # no checksum bytes
    entry += b"\x00" * ((-len(entry)) % 4)
    return struct.pack("<II", C13_CHECKSUMS, len(entry)) + entry


def _c13_lines(name_index=0, segment=SEG, offset=CODE_OFFSET, line=42,
               entries=None, bad_boundary=False):
    """0xF2 Lines subsection with one line block."""
    if entries is None:
        entries = [(offset, (line | 0x80000000))]  # statement bit
    block = struct.pack("<III", name_index, len(entries), 12 + 8 * len(entries))
    for off, flags in entries:
        block += struct.pack("<II", off, flags)
    fragment = struct.pack("<IHHI", offset, segment, 0, 0x100) + block
    length = len(fragment) + (4 if bad_boundary else 0)
    return struct.pack("<II", C13_LINES, length) + fragment


def _proc_symbol(name, segment=SEG, offset=CODE_OFFSET, kind=PROC_SYM):
    """A PROCSYM32 (or GPROC32) symbol record with its NUL-terminated name."""
    body = struct.pack("<8I", 0, 0, 0, 0x100, 0, 0, 0x1234, offset)
    body += struct.pack("<H", segment) + b"\x00"  # segment + flags
    body += name.encode("utf-8") + b"\x00"
    return struct.pack("<HH", len(body) + 2, kind) + body


def _module_stream(procs, c13, signature=b"\x04\x00\x00\x00"):
    return signature + b"".join(procs) + c13


def _file_info(path=PROJECT_PATH):
    """Minimal DBI FileInfo substream with one module and one source file."""
    encoded = path.encode("utf-8") + b"\x00"
    data = struct.pack("<HH", 1, 1) + struct.pack("<HH", 1, 1)
    data += struct.pack("<I", 0) + encoded
    return data


def _dbi(modi_size=None, module_stream_index=4, modi_bytes=None, bad_signature=False):
    """Minimal DBI stream with exactly one MODI record and a FileInfo substream."""
    if modi_bytes is None:
        obj_name = b"test.obj\x00"
        mod_name = b"test module\x00"
        header = struct.pack("<III", 0, 1, 0)  # unused fields
        header += struct.pack("<H", 0xFFFF)   # sym stream index (unused)
        header += struct.pack("<III", 0, 0, 0)  # sym/c11/c13 byte counts
        tail = mod_name + obj_name
        padded = header + tail
        padded += b"\x00" * ((-len(padded)) % 4)
        modi_bytes = padded
    if modi_size is None:
        modi_size = len(modi_bytes)
    file_info = _file_info()
    head = bytearray(64)
    struct.pack_into("<i", head, 0, 1 if bad_signature else -1)
    struct.pack_into("<I", head, 4, 19990903)
    struct.pack_into("<i", head, 8, 1)
    struct.pack_into("<H", head, 12, 0)   # global stream
    struct.pack_into("<H", head, 16, 0)   # public stream
    struct.pack_into("<H", head, 20, 0)   # sym stream
    struct.pack_into("<4i", head, 24, modi_size, 0, 0, len(file_info))
    return bytes(head) + modi_bytes + file_info


def _modinfo(sym_stream_index=4, sym_bytes=0, c11_bytes=0, c13_bytes=0,
             name=b"test module", obj=b"test.obj"):
    header = bytearray(64)
    struct.pack_into("<III", header, 0, 0, 1, 0)
    struct.pack_into("<H", header, 34, sym_stream_index)
    struct.pack_into("<III", header, 36, sym_bytes, c11_bytes, c13_bytes)
    tail = name + b"\x00" + obj + b"\x00"
    record = bytes(header) + tail
    return record + b"\x00" * ((-len(record)) % 4)


class _FixtureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def _write(self, name, data):
        path = os.path.join(self.tmp.name, name)
        with open(path, "wb") as f:
            f.write(data)
        return path

    def pair(self, *, cv_guid=GUID_A, cv_age=1, pdb_guid=GUID_A, pdb_age=1,
             pdb_name=b"symbols.pdb", tpi_records=6000, malformed_tpi=False,
             explicit_pdb=None, rdp_name=None, pdb_info=None, streams=None,
             min_tpi_records=5000, json_name=None, source_root=PROJECT_ROOT,
             source_path=PROJECT_PATH, with_mapping=True, function_name="msvc_kit::main",
             map_segment=SEG, map_offset=CODE_OFFSET, line=42,
             checksum_index=0, bad_c13_boundary=False, module_sym_stream=4):
        exe = self._write("sample.exe", _make_pe(cv_guid, cv_age, rdp_name or pdb_name.decode()))
        if streams is None:
            stream_data, offsets = _string_table_stream([source_path])
            name_offset = offsets[source_path] if source_path else 0
            procs = [_proc_symbol(function_name)] if with_mapping else []
            if with_mapping:
                c13 = _c13_checksums(name_offset) + _c13_lines(
                    name_index=checksum_index, segment=map_segment, offset=map_offset,
                    line=line, bad_boundary=bad_c13_boundary,
                )
            else:
                c13 = b""
            mod = _modinfo(
                sym_stream_index=module_sym_stream,
                sym_bytes=(4 + sum(len(p) for p in procs)) if procs else 0,
                c13_bytes=len(c13),
            )
            module_stream = _module_stream(procs, c13)
            streams = [b"", pdb_info if pdb_info is not None else _pdb_info(pdb_guid, pdb_age),
                       _malformed_tpi() if malformed_tpi else _tpi(tpi_records),
                       _dbi(modi_bytes=mod),
                       module_stream,  # stream 4: module symbol stream
                       stream_data]   # stream 5: C13 string table
        pdb = self._write(pdb_name.decode().replace("/", "_").replace("\\", "_"),
                          _make_msf(streams))
        report_path = os.path.join(self.tmp.name, json_name or "report.json")
        code, report = symbols_check.verify(
            exe, explicit_pdb=explicit_pdb or pdb, json_path=report_path,
            min_tpi_records=min_tpi_records, source_root=source_root,
        )
        with open(report_path, encoding="utf-8") as f:
            on_disk = json.load(f)
        self.assertEqual(on_disk, report)
        return code, report


def _make_pe(guid, age, pdb_name):
    """Build a minimal PE32+ with one .rdata section and a CodeView RSDS entry."""
    header = bytearray(0x200)
    header[0:2] = b"MZ"
    struct.pack_into("<I", header, 0x3C, 0x80)
    header[0x80:0x84] = b"PE\0\0"
    coff = 0x84
    struct.pack_into("<H", header, coff + 2, 1)      # one section
    struct.pack_into("<H", header, coff + 16, 240)   # size of optional header
    opt = coff + 20
    struct.pack_into("<H", header, opt, 0x20B)       # PE32+
    struct.pack_into("<II", header, opt + 112 + 6 * 8, 0x1000, 28)
    sec_off = opt + 240
    header[sec_off:sec_off + 8] = b".rdata\0\0"
    struct.pack_into("<IIII", header, sec_off + 8, 0x100, 0x1000, 0x400, 0x200)
    pe = bytes(header) + b"\x00" * (0x200 - len(header))

    cv = b"RSDS" + guid + struct.pack("<I", age) + pdb_name.encode() + b"\x00"
    debug_dir = struct.pack("<IIHHIII", 0, 0, 0, 0, 2, len(cv), 0x1100)
    rdata = bytearray(0x200)
    rdata[0:28] = debug_dir
    rdata[0x100:0x100 + len(cv)] = cv
    return pe + bytes(rdata)


class TestRecordCounter(unittest.TestCase):
    def test_empty(self):
        self.assertEqual(symbols_check.count_records(b"\x00\x00"), 0)

    def test_two_records(self):
        recs = struct.pack("<HH", 2, 0x1234) + struct.pack("<HHI", 4, 0x5678, 0)
        self.assertEqual(symbols_check.count_records(recs + b"\x00\x00"), 2)

    def test_zero_length_stops(self):
        self.assertEqual(symbols_check.count_records(b"\x00\x00" + b"\xff" * 20), 0)

    def test_malformed_record_raises(self):
        with self.assertRaises(ValueError):
            symbols_check.count_records(b"\x08\x00\x01")


class TestMandatoryVerification(_FixtureTest):
    def test_guid_match_age_match_passes_with_complete_identity(self):
        code, report = self.pair()
        self.assertEqual(code, 0)
        self.assertEqual(report["verdict"], "ok")
        self.assertTrue(report["identity_match"]["guid_match"])
        self.assertTrue(report["identity_match"]["age_match"])
        self.assertTrue(report["identity_match"]["complete_match"])
        self.assertGreater(report["module_count"], 0)
        self.assertGreater(report["function_symbols"], 0)
        self.assertGreater(report["verified_project_source_mappings"], 0)

    def test_guid_match_age_mismatch_fails(self):
        code, report = self.pair(pdb_age=2)
        self.assertEqual(code, symbols_check.EXIT_IDENTITY)
        self.assertEqual(report["verdict"], "identity_mismatch")
        self.assertTrue(report["identity_match"]["guid_match"])
        self.assertFalse(report["identity_match"]["age_match"])
        self.assertIn("GUID match=True", report["message"])
        self.assertIn("Age match=False", report["message"])

    def test_guid_mismatch_age_match_fails(self):
        code, report = self.pair(pdb_guid=GUID_B)
        self.assertEqual(code, symbols_check.EXIT_IDENTITY)
        self.assertFalse(report["identity_match"]["guid_match"])
        self.assertTrue(report["identity_match"]["age_match"])

    def test_pdb_identity_parse_failure_fails(self):
        code, report = self.pair(streams=[b"", b"bad", _tpi(6000)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_missing_pdb_info_stream_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")
        self.assertIn("TPI", report["message"])

    def test_missing_tpi_stream_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1)])
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")
        self.assertIn("TPI", report["message"])

    def test_malformed_tpi_stream_fails(self):
        code, report = self.pair(malformed_tpi=True)
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_unreadable_pdb_never_passes(self):
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, "symbols.pdb"))
        pdb = self._write("symbols.pdb", b"not an MSF file")
        report_path = os.path.join(self.tmp.name, "report.json")
        code, report = symbols_check.verify(exe, explicit_pdb=pdb, json_path=report_path)
        self.assertEqual(code, symbols_check.EXIT_INPUT)
        self.assertEqual(report["verdict"], "pdb_malformed")

    def test_diagnostic_parser_failure_is_mandatory(self):
        # A parser failure in DBI/content verification must never produce "ok".
        original = symbols_check.validate_debug_content
        try:
            symbols_check.validate_debug_content = lambda *_a, **_k: (_ for _ in ()).throw(
                RuntimeError("boom"))
            code, report = self.pair()
            self.assertNotEqual(code, 0)
            self.assertNotEqual(report.get("verdict"), "ok")
        finally:
            symbols_check.validate_debug_content = original

    def test_below_minimum_tpi_fails(self):
        code, report = self.pair(tpi_records=3)
        self.assertEqual(code, symbols_check.EXIT_STUB)
        self.assertEqual(report["verdict"], "insufficient_symbols")


class TestPdbFilename(_FixtureTest):
    def test_expected_filename_passes(self):
        code, _ = self.pair(pdb_name=b"symbols.pdb")
        self.assertEqual(code, 0)

    def test_explicit_pdb_filename_mismatch_fails(self):
        other = self._write("wrong.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        code, report = self.pair(explicit_pdb=other)
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")

    def test_rsds_path_with_directory_components_uses_basename(self):
        code, report = self.pair(
            pdb_name=b"symbols.pdb",
            rdp_name=r"C:\build\out\symbols.pdb",
            explicit_pdb=os.path.join(self.tmp.name, "symbols.pdb"),
        )
        self.assertEqual(code, 0)
        self.assertEqual(report["expected_pdb_name"], "symbols.pdb")

    def test_invalid_rsds_filename_fails(self):
        code, report = self.pair(pdb_name=b"symbols.pdb", rdp_name=r"C:\build\..\..\etc\passwd")
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")

    def test_empty_rsds_filename_fails(self):
        with self.assertRaises(ValueError):
            symbols_check._safe_pdb_basename("")
        with self.assertRaises(ValueError):
            symbols_check._safe_pdb_basename("\\")
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, ""))
        pdb = self._write("symbols.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        code, report = symbols_check.verify(exe, explicit_pdb=pdb)
        self.assertEqual(code, symbols_check.EXIT_PDB_NAME)
        self.assertEqual(report["verdict"], "pdb_name_mismatch")


class TestDbiContent(_FixtureTest):
    """Mandatory DBI/module/function/C13/source-line gates."""

    def test_missing_dbi_stream_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1), _tpi(6000)])
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "invalid_dbi")

    def test_malformed_dbi_header_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1), _tpi(6000), b"not dbi"])
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "invalid_dbi")

    def test_empty_module_information_fails(self):
        code, report = self.pair(streams=[b"", _pdb_info(GUID_A, 1), _tpi(6000), _dbi(modi_bytes=b"")])
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "invalid_dbi")

    def test_invalid_module_symbol_stream_index_fails(self):
        code, report = self.pair(module_sym_stream=99)
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "invalid_dbi")

    def test_module_with_no_procedure_records_fails(self):
        code, report = self.pair(with_mapping=False)
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "no_function_symbols")

    def test_procedure_without_source_line_records_fails(self):
        stream_data, offsets = _string_table_stream([PROJECT_PATH])
        procs = [_proc_symbol("msvc_kit::main")]
        mod = _modinfo(sym_stream_index=4, sym_bytes=4 + sum(len(p) for p in procs), c13_bytes=0)
        streams = [b"", _pdb_info(GUID_A, 1), _tpi(6000), _dbi(modi_bytes=mod),
                   _module_stream(procs, b""), stream_data]
        code, report = self.pair(streams=streams)
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "no_source_lines")

    def test_c13_invalid_boundaries_fail(self):
        code, report = self.pair(bad_c13_boundary=True)
        self.assertNotEqual(code, 0)

    def test_source_file_index_mismatch_fails(self):
        # Checksum entry only defines offset 0; referencing offset 40 is invalid.
        code, report = self.pair(checksum_index=40)
        self.assertNotEqual(code, 0)

    def test_procedure_line_address_mismatch_fails(self):
        code, report = self.pair(map_offset=CODE_OFFSET + 0x100)
        self.assertNotEqual(code, 0)
        self.assertIn(report.get("verdict"), ("no_function_symbols", "no_source_lines"))

    def test_valid_function_to_source_mapping_passes(self):
        code, report = self.pair()
        self.assertEqual(code, 0)
        mapping = report["diagnostic"]["verified_source_line_mapping"]
        self.assertEqual(mapping["function"], "msvc_kit::main")
        self.assertIn("src\\main.rs", mapping["source"])

    def test_mapping_to_dependency_only_fails(self):
        code, report = self.pair(source_path=DEPENDENCY_PATH)
        self.assertNotEqual(code, 0)
        self.assertEqual(report.get("verdict"), "no_project_mapping")

    def test_mapping_to_msvc_kit_source_passes(self):
        code, report = self.pair(source_path=PROJECT_PATH, function_name="msvc_kit::version::parse")
        self.assertEqual(code, 0)
        self.assertGreater(report["verified_project_source_mappings"], 0)

    def test_relative_and_forward_slash_project_paths(self):
        # A recorded path with forward slashes and a relative prefix must normalize.
        rel = "src/main.rs"
        code, report = self.pair(source_path=rel, source_root=PROJECT_ROOT)
        self.assertEqual(code, 0)

    def test_windows_case_insensitive_root(self):
        code, report = self.pair(source_path="d:\\A\\MSVC-KIT-RS\\MSVC-KIT-RS\\SRC\\main.rs")
        self.assertEqual(code, 0)


class TestProjectSourceScope(_FixtureTest):
    """Only files in the checkout's ``src/`` tree satisfy the project gate.

    Each fixture synthesizes a real PROCSYM32 -> C13 FileChecksums -> Lines
    chain, so a rejection here is the project-scope rule rejecting a genuinely
    mapped function/line, not a filename comparison.
    """

    def assert_accepted(self, source, source_root=PROJECT_ROOT):
        code, report = self.pair(source_path=source, source_root=source_root)
        self.assertEqual(code, 0, report.get("message"))
        self.assertEqual(report["verdict"], "ok")
        self.assertEqual(report["diagnostic"]["verified_source_line_mappings"], 1)
        self.assertGreater(report["diagnostic"]["verified_project_source_mappings"], 0)

    def assert_rejected(self, source, source_root=PROJECT_ROOT):
        code, report = self.pair(source_path=source, source_root=source_root)
        self.assertEqual(code, symbols_check.EXIT_NO_PROJECT_MAPPING, report.get("message"))
        self.assertEqual(report["verdict"], "no_project_mapping")
        # The PDB contains valid functions and a verified function->line
        # mapping; only the project-source scope rejects the file.
        self.assertGreater(report["diagnostic"]["verified_source_line_mappings"], 0)
        self.assertEqual(report["diagnostic"]["verified_project_source_mappings"], 0)

    # ---- accepted -----------------------------------------------------
    def test_valid_mapping_into_src_main_rs(self):
        self.assert_accepted(PROJECT_PATH)

    def test_valid_mapping_into_src_bin_msvc_kit_rs(self):
        self.assert_accepted(PROJECT_ROOT + "\\src\\bin\\msvc-kit.rs")

    def test_valid_relative_source_path(self):
        self.assert_accepted("src\\main.rs")

    def test_valid_relative_forward_slash_source_path(self):
        self.assert_accepted("src/main.rs")

    def test_valid_windows_absolute_forward_slashes(self):
        self.assert_accepted(PROJECT_ROOT.replace("\\", "/") + "/src/main.rs")

    def test_valid_windows_absolute_case_insensitive(self):
        self.assert_accepted(PROJECT_ROOT.upper() + "\\SRC\\MAIN.RS")

    def test_dot_segments_are_normalized(self):
        self.assert_accepted(PROJECT_ROOT + "\\src\\..\\src\\main.rs")

    def test_mapping_carries_real_function_address_and_line(self):
        code, report = self.pair(
            source_path=PROJECT_ROOT + "\\src\\main.rs", line=321,
        )
        self.assertEqual(code, 0)
        mapping = report["diagnostic"]["sample_project_source_mappings"][0]
        self.assertEqual(mapping["function"], "msvc_kit::main")
        self.assertEqual(mapping["line"], 321)
        self.assertEqual(mapping["segment"], SEG)
        self.assertEqual(mapping["offset"], CODE_OFFSET)

    # ---- rejected -----------------------------------------------------
    def test_tests_directory_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\tests\\example.rs")

    def test_examples_directory_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\examples\\example.rs")

    def test_benches_directory_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\benches\\example.rs")

    def test_root_level_build_rs_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\build.rs")

    def test_other_file_under_repository_root_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\scripts\\helper.rs")

    def test_src_prefixed_directory_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\srcx\\main.rs")

    def test_rust_standard_library_source_rejected(self):
        self.assert_rejected(
            "/rustc/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf/library/core/src/str/mod.rs"
        )

    def test_cargo_registry_source_rejected(self):
        self.assert_rejected(
            "C:\\Users\\runneradmin\\.cargo\\registry\\src\\index.crates.io-1949cf8c6b5b557f"
            "\\serde-1.0.0\\src\\lib.rs"
        )

    def test_absolute_path_outside_checkout_rejected(self):
        self.assert_rejected("C:\\temp\\msvc-kit-rs\\src\\main.rs")

    def test_sibling_checkout_with_shared_prefix_rejected(self):
        self.assert_rejected("D:\\a\\msvc-kit-rs\\msvc-kit-rs-copy\\src\\main.rs")

    def test_external_path_embedding_project_directory_rejected(self):
        self.assert_rejected("C:\\mirror\\" + PROJECT_ROOT + "\\src\\main.rs")

    def test_traversal_out_of_src_rejected(self):
        self.assert_rejected("src\\..\\..\\outside.rs")

    def test_traversal_out_of_repository_rejected(self):
        self.assert_rejected("..\\..\\outside.rs")

    def test_absolute_traversal_out_of_src_rejected(self):
        self.assert_rejected(PROJECT_ROOT + "\\src\\..\\..\\outside.rs")

    def test_drive_relative_path_rejected(self):
        self.assert_rejected("D:src\\main.rs")


class TestProjectSourcePathRules(unittest.TestCase):
    """Direct path-normalization rules behind ``_is_project_source``."""

    ROOT = PROJECT_ROOT

    def test_accepts_only_normalized_src_subtree(self):
        for path in (
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\main.rs",
            "D:/a/msvc-kit-rs/msvc-kit-rs/src/main.rs",
            "d:\\A\\MSVC-KIT-RS\\MSVC-KIT-RS\\SRC\\BIN\\MSVC-KIT.RS",
            "\\\\?\\D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\main.rs",
            "src\\main.rs",
            "src/bin/msvc-kit.rs",
            ".\\src\\main.rs",
            "src\\nested\\..\\main.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\..\\src\\main.rs",
        ):
            with self.subTest(path=path):
                self.assertTrue(symbols_check._is_project_source(path, self.ROOT))

    def test_rejects_everything_outside_src(self):
        for path in (
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\build.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\tests\\example.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\examples\\example.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\benches\\example.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\srcx\\main.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\main.txt",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs\\src\\..\\..\\outside.rs",
            "src\\..\\..\\outside.rs",
            "..\\src\\main.rs",
            "C:\\Users\\runneradmin\\.cargo\\registry\\src\\serde-1.0.0\\src\\lib.rs",
            "/rustc/abc/library/core/src/str/mod.rs",
            "C:\\temp\\msvc-kit-rs\\src\\main.rs",
            "D:\\a\\msvc-kit-rs\\msvc-kit-rs-copy\\src\\main.rs",
            "D:src\\main.rs",
            "",
            None,
        ):
            with self.subTest(path=path):
                self.assertFalse(symbols_check._is_project_source(path, self.ROOT))

    def test_posix_absolute_project_path(self):
        root = "/home/runner/work/msvc-kit-rs/msvc-kit-rs"
        self.assertTrue(symbols_check._is_project_source(root + "/src/main.rs", root))
        self.assertFalse(
            symbols_check._is_project_source("/home/runner/work/other/src/main.rs", root)
        )

    def test_unc_checkout_paths(self):
        root = "\\\\server\\share\\msvc-kit-rs"
        self.assertTrue(symbols_check._is_project_source(root + "\\src\\main.rs", root))
        self.assertFalse(
            symbols_check._is_project_source("\\\\other\\share\\msvc-kit-rs\\src\\main.rs", root)
        )

    def test_missing_source_root_rejects_everything(self):
        self.assertFalse(symbols_check._is_project_source("src\\main.rs", ""))
        self.assertFalse(symbols_check._is_project_source("src\\main.rs", None))


class TestProjectSourceSymlinks(unittest.TestCase):
    """Symlinks may not smuggle external files into the accepted src tree."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def _symlink_or_skip(self, target, link, is_dir=False):
        try:
            os.symlink(target, link, target_is_directory=is_dir)
        except (OSError, NotImplementedError):
            self.skipTest("symlink creation is not permitted on this host")

    def test_symlinked_source_file_outside_src_rejected(self):
        root = os.path.join(self.tmp.name, "repo")
        os.makedirs(os.path.join(root, "src"))
        outside = os.path.join(self.tmp.name, "outside.rs")
        with open(outside, "w", encoding="utf-8") as f:
            f.write("fn main() {}\n")
        link = os.path.join(root, "src", "evil.rs")
        self._symlink_or_skip(outside, link)
        self.assertFalse(symbols_check._is_project_source(link, root))
        self.assertFalse(symbols_check._is_project_source("src\\evil.rs", root))

    def test_real_source_file_inside_src_accepted(self):
        root = os.path.join(self.tmp.name, "repo")
        os.makedirs(os.path.join(root, "src"))
        real = os.path.join(root, "src", "main.rs")
        with open(real, "w", encoding="utf-8") as f:
            f.write("fn main() {}\n")
        self.assertTrue(symbols_check._is_project_source(real, root))
        self.assertTrue(symbols_check._is_project_source("src\\main.rs", root))

    def test_symlinked_src_directory_escaping_checkout_rejected(self):
        root = os.path.join(self.tmp.name, "repo")
        os.makedirs(root)
        outside_src = os.path.join(self.tmp.name, "outside_src")
        os.makedirs(outside_src)
        with open(os.path.join(outside_src, "main.rs"), "w", encoding="utf-8") as f:
            f.write("fn main() {}\n")
        self._symlink_or_skip(outside_src, os.path.join(root, "src"), is_dir=True)
        self.assertFalse(symbols_check._is_project_source("src\\main.rs", root))


class TestManifest(_FixtureTest):
    def _manifest(self, **kwargs):
        exe = self._write("sample.exe", _make_pe(kwargs.get("cv_guid", GUID_A),
                                                  kwargs.get("cv_age", 1),
                                                  kwargs.get("rdp_name", "symbols.pdb")))
        pdb = self._write("symbols.pdb", _make_msf([b"", _pdb_info(kwargs.get("pdb_guid", GUID_A), kwargs.get("pdb_age", 1)),
                                                    _tpi(6000)]))
        output = os.path.join(self.tmp.name, "manifest.json")
        code = symbols_manifest.main([
            "--exe", exe, "--pdb", pdb, "--tag", "v1.2.3", "--sha", "abc123",
            "--target", "x86_64-pc-windows-msvc", "--output", output,
        ])
        return code, output

    def test_manifest_reports_full_identity_match(self):
        code, output = self._manifest()
        self.assertEqual(code, 0)
        with open(output, encoding="utf-8") as f:
            manifest = json.load(f)
        pdb = manifest["pdb"]
        self.assertTrue(pdb["guid_match"])
        self.assertTrue(pdb["age_match"])
        self.assertTrue(pdb["complete_identity_match"])
        self.assertEqual(pdb["guid"], GUID_A.hex().upper())
        self.assertEqual(pdb["age"], 1)
        self.assertEqual(pdb["codeview_guid"], GUID_A.hex().upper())
        self.assertEqual(pdb["codeview_age"], 1)
        self.assertEqual(manifest["release_tag"], "v1.2.3")
        self.assertEqual(manifest["source_commit_sha"], "abc123")
        self.assertEqual(manifest["target_triple"], "x86_64-pc-windows-msvc")
        self.assertIn("sha256", manifest["exe"])
        self.assertIn("sha256", manifest["pdb"])

    def test_manifest_identity_mismatch_fails_without_output(self):
        with self.assertRaises(SystemExit):
            self._manifest(pdb_age=42)
        self.assertFalse(os.path.exists(os.path.join(self.tmp.name, "manifest.json")))

    def test_manifest_filename_mismatch_fails_without_output(self):
        exe = self._write("sample.exe", _make_pe(GUID_A, 1, "symbols.pdb"))
        pdb = self._write("other.pdb", _make_msf([b"", _pdb_info(GUID_A, 1), _tpi(6000)]))
        output = os.path.join(self.tmp.name, "manifest.json")
        with self.assertRaises(SystemExit):
            symbols_manifest.main([
                "--exe", exe, "--pdb", pdb, "--tag", "v1.2.3", "--sha", "abc123",
                "--target", "x86_64-pc-windows-msvc", "--output", output,
            ])
        self.assertFalse(os.path.exists(output))


class TestTpiGate(unittest.TestCase):
    def test_stub_pdb_has_few_records(self):
        guid = bytes(range(16))
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "stub.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(guid, 1), _tpi(3)]))
            self.assertEqual(symbols_check.tpi_record_count(path), 3)
            rec = symbols_check.read_pdb_guid_age(path)
            self.assertEqual(rec["guid_bytes"], guid)
            self.assertEqual(rec["age"], 1)

    def test_full_pdb_has_many_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "full.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(bytes(16), 7), _tpi(6000)]))
            self.assertEqual(symbols_check.tpi_record_count(path), 6000)

    def test_missing_tpi_stream_raises(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "notpi.pdb")
            with open(path, "wb") as f:
                f.write(_make_msf([b"", _pdb_info(GUID_A, 1)]))
            with self.assertRaises(ValueError):
                symbols_check.tpi_record_count(path)


class TestSourcePathScan(unittest.TestCase):
    def test_finds_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "paths.pdb")
            with open(path, "wb") as f:
                f.write(b"\x00C:\\work\\src\\main.rs\x00/rustc/abc/library/core/src/lib.rs\x00")
            hits = symbols_check.scan_source_paths(path)
            self.assertEqual(len(hits), 2)
            self.assertTrue(any("main.rs" in h for h in hits))

    def test_ignores_bare_filenames(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "paths.pdb")
            with open(path, "wb") as f:
                f.write(b"\x00main.rs\x00")
            self.assertEqual(symbols_check.scan_source_paths(path), [])


class TestRustcVersionParser(unittest.TestCase):
    def test_parse(self):
        text = ("rustc 1.100.1 (20ddd0171 2026-11-25)\n"
                "binary: rustc\n"
                "commit-hash: 20ddd01716a87c0fcf06ae4752d85a4abc15bcdf\n"
                "commit-date: 2026-11-25\n"
                "host: x86_64-pc-windows-msvc\n"
                "release: 1.100.1\n"
                "LLVM version: 23.1.5\n")
        out = symbols_manifest.parse_rustc_version(text)
        self.assertEqual(out["host"], "x86_64-pc-windows-msvc")
        self.assertEqual(out["release"], "1.100.1")
        self.assertEqual(out["commit-hash"], "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf")


if __name__ == "__main__":
    unittest.main()
