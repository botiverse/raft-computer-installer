#!/usr/bin/env python3
"""Build and assemble native installer releases using Python's standard library."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]
TARGETS = {"darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-x64"}


def target_key():
    system = {"Darwin": "darwin", "Linux": "linux", "Windows": "win32"}.get(platform.system())
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x64", "amd64": "x64"}.get(platform.machine().lower())
    target = f"{system}-{arch}"
    if target not in TARGETS:
        raise ValueError(f"unsupported native target: {target}")
    return target


def identity(path):
    digest = hashlib.sha256()
    size = 0
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
            size += len(block)
    return {"sha256": digest.hexdigest(), "size": size}


def sign(path):
    if platform.system() == "Darwin":
        subprocess.run(["codesign", "--force", "--sign", os.environ.get("RAFT_CODESIGN_IDENTITY", "-"), str(path)], check=True)
        subprocess.run(["codesign", "--verify", "--strict", str(path)], check=True)


def assemble(output, require_all=False):
    output = Path(output).resolve()
    output.mkdir(parents=True, exist_ok=True)
    for name in ("install.sh", "install.ps1"):
        shutil.copy2(ROOT / "bootstrap" / name, output / name)
    (output / "install.sh").chmod(0o755)
    inventory = {name: identity(output / name) for name in ("install.sh", "install.ps1")}
    found = set()
    for target in sorted(TARGETS):
        name = "raft-computer-installer" + (".exe" if target.startswith("win32-") else "")
        relative = f"native/{target}/{name}"
        binary = output / relative
        if not binary.is_file():
            continue
        assert_no_fixture_hooks(binary)
        found.add(target)
        inventory[relative] = identity(binary)
        # One self-supervising executable per platform; no runner sidecar.
        sums = binary.parent / "SHA256SUMS"
        sums.write_text(f"{inventory[relative]['sha256']}  {relative}\n", encoding="utf-8", newline="\n")
        inventory[f"native/{target}/SHA256SUMS"] = identity(sums)
    if not found or (require_all and found != TARGETS):
        raise ValueError(f"incomplete native release: {sorted(found)}")
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text())
    version = cargo["package"]["version"]
    tag = os.environ.get("GITHUB_REF_NAME", "")
    if os.environ.get("GITHUB_REF_TYPE") == "tag" and tag != f"v{version}":
        raise ValueError("release tag does not match Cargo.toml version")
    locked = tomllib.loads((ROOT / "Cargo.lock").read_text())
    k = next(package for package in locked["package"] if package["name"] == "k-carrier")
    if k.get("source") != "registry+https://github.com/rust-lang/crates.io-index" or cargo["dependencies"]["k-carrier"] != "=" + k["version"]:
        raise ValueError("K must be an exact crates.io dependency matching Cargo.lock")
    manifest = {"schema": "raft-computer-installer/release/v3", "installerVersion": version,
                "gitCommit": os.environ.get("GITHUB_SHA"), "kVersion": k["version"], "kChecksum": k["checksum"],
                "files": inventory}
    path = output / "installer-manifest.json"
    path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8", newline="\n")
    checksums = {**inventory, "installer-manifest.json": identity(path)}
    (output / "SHA256SUMS").write_text("".join(f"{info['sha256']}  {name}\n" for name, info in sorted(checksums.items())), encoding="utf-8", newline="\n")
    return manifest


# Linux installers link statically against musl so one binary runs on every
# distribution regardless of its glibc (Rocky/RHEL 9 ship 2.34; a host-glibc
# build on the Ubuntu 24.04 runner demanded GLIBC_2.39 and refused to load).
# The Computer product itself is not affected: only the installer is rebuilt.
LINUX_MUSL_TRIPLES = {"linux-x64": "x86_64-unknown-linux-musl", "linux-arm64": "aarch64-unknown-linux-musl"}


def rust_triple(target):
    return LINUX_MUSL_TRIPLES.get(target)


# DLLs a binary must not import on Windows: the VC++ runtime is not part of
# Windows, and the UCRT forwarders mean a dynamically linked C runtime.
WINDOWS_CRT_DLL_PREFIXES = ("vcruntime", "msvcp", "ucrtbase", "api-ms-win-crt-")


def pe_imported_dlls(data):
    """Names of the DLLs a PE image imports (lower case), from its import table."""
    if data[:2] != b"MZ":
        raise ValueError("not a PE image")
    (pe,) = struct.unpack_from("<I", data, 0x3C)
    if data[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a PE image")
    sections_count, optional_size = struct.unpack_from("<H12xH", data, pe + 6)
    optional = pe + 24
    (magic,) = struct.unpack_from("<H", data, optional)
    directories = optional + (112 if magic == 0x20B else 96)
    import_rva, _ = struct.unpack_from("<II", data, directories + 8)
    sections = []
    for index in range(sections_count):
        entry = optional + optional_size + index * 40
        virtual_size, virtual_address, raw_size, raw_offset = struct.unpack_from("<IIII", data, entry + 8)
        sections.append((virtual_address, max(virtual_size, raw_size), raw_offset))

    def offset(rva):
        for virtual_address, size, raw_offset in sections:
            if virtual_address <= rva < virtual_address + size:
                return rva - virtual_address + raw_offset
        raise ValueError(f"RVA {rva:#x} is in no section")

    names = []
    if import_rva == 0:
        return names
    descriptor = offset(import_rva)
    while True:
        fields = struct.unpack_from("<IIIII", data, descriptor)
        if not any(fields):
            return names
        start = offset(fields[3])
        names.append(data[start:data.index(b"\0", start)].decode("ascii").lower())
        descriptor += 20


def assert_static_windows_crt(binary):
    """A Windows binary must start on a clean Windows: no C runtime DLL imports."""
    linked = [name for name in pe_imported_dlls(Path(binary).read_bytes()) if name.startswith(WINDOWS_CRT_DLL_PREFIXES)]
    if linked:
        raise ValueError(f"Windows binary imports the C runtime ({', '.join(linked)}), which a clean Windows lacks: {binary}")


def assert_portable_linux(binary):
    """A Linux installer must carry no glibc version references at all."""
    data = Path(binary).read_bytes()
    if b"GLIBC_" in data:
        raise ValueError(f"Linux installer references glibc symbols: {binary}")
    if b"/lib/ld-linux" in data or b"/lib64/ld-linux" in data:
        raise ValueError(f"Linux installer requests the glibc dynamic loader: {binary}")


def build(output, fixtures=False):
    output = Path(output).resolve()
    target = target_key()
    triple = rust_triple(target)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    environment = {**os.environ, "CARGO_TARGET_DIR": str(target_dir)}
    built = target_dir / triple / "release" if triple else target_dir / "release"
    if target.startswith("win32-"):
        # The Windows installer embeds the launcher Raft Desktop's logon task
        # runs (build.rs) and publishes it next to raft-computer.exe.
        subprocess.run(["cargo", "build", "--locked", "--release", "--bin", "raft-computer-launch"], cwd=ROOT, check=True, env=environment)
        launcher = built / "raft-computer-launch.exe"
        if not launcher.is_file() or launcher.stat().st_size == 0:
            raise ValueError("the Windows launcher was not built")
        assert_static_windows_crt(launcher)
        environment["RAFT_COMPUTER_LAUNCHER_EXE"] = str(launcher)
    target_args = ["--target", triple] if triple else []
    # The published installer is built on its own, never with the
    # verification-fixture feature: features apply to the whole package in
    # one cargo invocation, so building the fixture alongside it would
    # compile any fixture-only code into the shipped binary too.
    command = ["cargo", "build", "--locked", "--release", "--bin", "raft-computer-installer", *target_args]
    subprocess.run(command, cwd=ROOT, check=True, env=environment)
    name = "raft-computer-installer" + (".exe" if os.name == "nt" else "")
    binary = output / "native" / target / name
    binary.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built / name, binary)
    binary.chmod(0o755)
    if triple:
        assert_portable_linux(binary)
    if target.startswith("win32-"):
        assert_static_windows_crt(binary)
    assert_no_fixture_hooks(binary)
    sign(binary)
    if fixtures:
        subprocess.run(["cargo", "build", "--locked", "--release", "--features", "verification-fixture",
            "--bin", "raft-computer-fixture", *target_args], cwd=ROOT, check=True, env=environment)
        name = "raft-computer-fixture" + (".exe" if os.name == "nt" else "")
        fixture = output / "fixtures" / name
        fixture.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built / name, fixture)
        fixture.chmod(0o755)
    return assemble(output)


# Every test-only variable the native fixture reads starts with this prefix.
FIXTURE_MARKER = b"RCI_FIXTURE"


def assert_no_fixture_hooks(binary):
    """A published installer reads no test-only variable."""
    if FIXTURE_MARKER in Path(binary).read_bytes():
        raise ValueError(f"installer contains a test-only hook ({FIXTURE_MARKER.decode()}): {binary}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    parser.add_argument("--fixtures", action="store_true")
    parser.add_argument("--assemble", action="store_true", help="assemble already built platform artifacts")
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    result = assemble(args.output, args.require_all) if args.assemble else build(args.output, args.fixtures)
    print(json.dumps({"version": result["installerVersion"], "files": sorted(result["files"])}))
