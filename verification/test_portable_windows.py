"""Windows binaries must start on a clean Windows: no C runtime DLL imports.

A clean Windows has no Microsoft VC++ runtime. An installer that imports
VCRUNTIME140.dll is refused by the loader (0xC0000135) before it can say
anything, so re-running the install command there fails silently (Windows
reinstall check, 12-02). .cargo/config.toml links the C runtime statically;
these tests pin the import-table rule on synthetic images and check the built
artifact on Windows, so removing that setting cannot pass silently.
"""
import struct
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import build  # noqa: E402
from harness import DIST, SUFFIX, TARGET  # noqa: E402


def pe_image(dlls):
    """A minimal PE32+ image whose import table names `dlls`."""
    pe = 0x40
    optional_size = 112 + 16 * 8
    section_table = pe + 24 + optional_size
    raw_offset, rva, size = 0x200, 0x1000, 0x200
    data = bytearray(raw_offset + size)
    data[0:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, pe)
    data[pe:pe + 4] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", data, pe + 4, 0x8664, 1, 0, 0, 0, optional_size, 0x22)
    struct.pack_into("<H", data, pe + 24, 0x20B)
    struct.pack_into("<II", data, pe + 24 + 112 + 8, rva, 20 * (len(dlls) + 1))
    data[section_table:section_table + 8] = b".idata\0\0"
    struct.pack_into("<IIII", data, section_table + 8, size, rva, size, raw_offset)
    name_rva = rva + 20 * (len(dlls) + 1)
    for index, dll in enumerate(dlls):
        struct.pack_into("<IIIII", data, raw_offset + 20 * index, 0, 0, 0, name_rva, 0)
        encoded = dll.encode("ascii") + b"\0"
        start = raw_offset + name_rva - rva
        data[start:start + len(encoded)] = encoded
        name_rva += len(encoded)
    return bytes(data)


class StaticWindowsCrtRule(unittest.TestCase):
    def check(self, dlls):
        blob = Path(self.id() + ".exe")
        blob.write_bytes(pe_image(dlls))
        try:
            build.assert_static_windows_crt(blob)
        finally:
            blob.unlink()

    def test_import_table_is_read(self):
        self.assertEqual(build.pe_imported_dlls(pe_image(["KERNEL32.dll", "ws2_32.dll"])), ["kernel32.dll", "ws2_32.dll"])

    def test_system_dlls_pass(self):
        self.check(["KERNEL32.dll", "ADVAPI32.dll", "ws2_32.dll", "bcryptprimitives.dll", "ntdll.dll"])

    def test_vc_runtime_is_rejected(self):
        for dll in ("VCRUNTIME140.dll", "vcruntime140_1.dll", "MSVCP140.dll", "ucrtbase.dll", "api-ms-win-crt-runtime-l1-1-0.dll"):
            with self.subTest(dll=dll), self.assertRaises(ValueError):
                self.check(["KERNEL32.dll", dll])

    def test_non_pe_is_rejected(self):
        with self.assertRaises(ValueError):
            build.pe_imported_dlls(b"\x7fELF" + b"\0" * 64)


@unittest.skipUnless(TARGET.startswith("win32-"), "Windows artifact only")
class BuiltWindowsInstaller(unittest.TestCase):
    def test_built_installer_links_the_c_runtime_statically(self):
        binary = DIST / "native" / TARGET / ("raft-computer-installer" + SUFFIX)
        imported = build.pe_imported_dlls(binary.read_bytes())
        self.assertIn("kernel32.dll", imported)
        build.assert_static_windows_crt(binary)


if __name__ == "__main__":
    unittest.main()
