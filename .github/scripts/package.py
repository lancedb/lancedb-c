#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The LanceDB Authors
"""Create and verify relocatable lancedb-c shared-library packages.

The package layout is the contract the later pure-Go loader consumes:

    lancedb-c-<commit>-<target>/
      LICENSE
      include/lancedb.h
      lib/<shared library>
      lib/<import library>       (Windows only)
      lib/<soname>               (Linux; lib/liblancedb.so is the link)
      manifest.json
      SHA256SUMS

`target` uses the Go toolchain's GOOS-GOARCH names. The manifest records the
Git-tag-derived binding version, commit, locked Rust crates and packaged files.
"""

from __future__ import annotations

import argparse
import dataclasses
import gzip
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

from check_exports import verify_library
from version import DEV_VERSION, is_stable, parse_resolved, resolve_version, soversion


SCHEMA_VERSION = 1
PACKAGE_NAME = "lancedb-c"
HEADER_VERSION_DEFAULT = (
    "#define LANCEDB_VERSION_MAJOR 0\n"
    "#define LANCEDB_VERSION_MINOR 0\n"
    "#define LANCEDB_VERSION_PATCH 0\n"
    '#define LANCEDB_VERSION_STRING "0.0.0-dev"'
)
_HEADER_VERSION_CORE = re.compile(r"^([0-9]+)[.]([0-9]+)[.]([0-9]+)")
CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
_LANCE_CRATES = ("lance", "lance-io", "lance-namespace")
_SDK_CRATES = ("lancedb", *_LANCE_CRATES)
_PACKAGE_SECTION = re.compile(r"^\[\[package\]\]\s*$", re.MULTILINE)
_PACKAGE_FIELD = re.compile(r"^(name|version|source|checksum) = (.+)$")
_SHA256 = re.compile(r"[0-9a-f]{64}")


@dataclasses.dataclass(frozen=True)
class Target:
    name: str
    triple: str
    os: str
    arch: str
    library: str
    import_library: str | None = None


TARGETS = {
    "x86_64-unknown-linux-gnu": Target(
        "linux-amd64", "x86_64-unknown-linux-gnu", "linux", "x86_64", "liblancedb.so"
    ),
    "aarch64-unknown-linux-gnu": Target(
        "linux-arm64", "aarch64-unknown-linux-gnu", "linux", "aarch64", "liblancedb.so"
    ),
    "aarch64-apple-darwin": Target(
        "darwin-arm64", "aarch64-apple-darwin", "darwin", "aarch64", "liblancedb.dylib"
    ),
    "x86_64-pc-windows-msvc": Target(
        "windows-amd64",
        "x86_64-pc-windows-msvc",
        "windows",
        "x86_64",
        "lancedb.dll",
        "lancedb.dll.lib",
    ),
    "aarch64-pc-windows-msvc": Target(
        "windows-arm64",
        "aarch64-pc-windows-msvc",
        "windows",
        "aarch64",
        "lancedb.dll",
        "lancedb.dll.lib",
    ),
}


def target_for(value: str) -> Target:
    if value in TARGETS:
        return TARGETS[value]
    for target in TARGETS.values():
        if target.name == value:
            return target
    raise SystemExit(f"unsupported target {value!r}; expected one of {sorted(TARGETS)}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_lf(path: Path, text: str) -> None:
    """Write UTF-8 text with canonical LF newlines, including on Windows."""
    path.write_bytes(text.encode("utf-8"))


def package_version(repo_root: Path) -> str:
    try:
        return resolve_version(repo_root)
    except ValueError as error:
        raise SystemExit(str(error)) from error


def render_header(source: bytes, version: str) -> bytes:
    """Return the public header rendered with a resolved build version."""
    try:
        resolved = parse_resolved(version)
    except ValueError as error:
        raise SystemExit(str(error)) from error
    match = _HEADER_VERSION_CORE.match(resolved)
    if not match:
        raise SystemExit(f"cannot render lancedb-c version {resolved!r} without a numeric core")
    if b"\r" in source:
        raise SystemExit("the public header must use LF line endings")
    try:
        text = source.decode("utf-8")
    except UnicodeDecodeError as error:
        raise SystemExit(f"the public header is not UTF-8: {error}") from error
    occurrences = text.count(HEADER_VERSION_DEFAULT)
    if occurrences != 1:
        raise SystemExit(
            "the public header must contain exactly one default LANCEDB_VERSION block, "
            f"found {occurrences}"
        )
    rendered = (
        f"#define LANCEDB_VERSION_MAJOR {match.group(1)}\n"
        f"#define LANCEDB_VERSION_MINOR {match.group(2)}\n"
        f"#define LANCEDB_VERSION_PATCH {match.group(3)}\n"
        f'#define LANCEDB_VERSION_STRING "{resolved}"'
    )
    output = text.replace(HEADER_VERSION_DEFAULT, rendered).encode("utf-8")
    if b"\r" in output:
        raise SystemExit("the rendered public header must use LF line endings")
    return output


def set_github_output(**values: str) -> None:
    output = os.environ.get("GITHUB_OUTPUT")
    if not output:
        return
    with Path(output).open("a", encoding="utf-8") as file:
        for key, value in values.items():
            file.write(f"{key}={value}\n")


def copy_file(source: Path, destination: Path, mode: int) -> None:
    if not source.is_file():
        raise SystemExit(f"missing package input: {source}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)
    destination.chmod(mode)


def library_members(target: Target, version: str) -> set[str]:
    """Return the package-relative library members for a target.

    Linux carries a versioned SONAME beside the unversioned linker name. The
    unversioned path stays in the manifest because that is what package
    consumers open.
    """
    members = {f"lib/{target.library}"}
    if target.os == "linux":
        members.add(f"lib/{target.library}.{soversion(version)}")
    if target.import_library:
        members.add(f"lib/{target.import_library}")
    return members


def create_symlink(link_target: str, link_path: Path) -> None:
    link_path.parent.mkdir(parents=True, exist_ok=True)
    os.symlink(link_target, link_path)


def write_deterministic_tar(
    source_root: Path, archive: Path, file_modes: dict[str, int]
) -> None:
    """Write a tar.gz with stable metadata so identical inputs give identical bytes."""
    with archive.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
            with tarfile.open(
                fileobj=compressed, mode="w", format=tarfile.GNU_FORMAT
            ) as tar:
                for path in sorted(source_root.rglob("*")):
                    relative = path.relative_to(source_root).as_posix()
                    arcname = f"{source_root.name}/{relative}"
                    info = tar.gettarinfo(str(path), arcname=arcname)
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.mtime = 0
                    if path.is_symlink():
                        if relative not in file_modes:
                            raise SystemExit(f"no deterministic mode for package member: {relative}")
                        if os.path.isabs(info.linkname):
                            raise SystemExit(f"package symlink must be relative: {relative}")
                        info.size = 0
                        info.mode = file_modes[relative]
                        tar.addfile(info)
                    elif path.is_dir():
                        # Preserve staged modes during promotion. New packages
                        # use a fixed mode independent of the caller's umask.
                        info.mode = file_modes.get(relative, 0o755)
                        tar.addfile(info)
                    else:
                        if relative not in file_modes:
                            raise SystemExit(f"no deterministic mode for package member: {relative}")
                        info.mode = file_modes[relative]
                        with path.open("rb") as file:
                            tar.addfile(info, file)


def extract_tar(archive: Path, destination: Path) -> dict[str, int]:
    destination = destination.resolve()
    destination.mkdir(parents=True, exist_ok=True)
    modes = {}
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar.getmembers():
            if member.name in modes:
                raise SystemExit(f"duplicate archive member: {member.name}")
            modes[member.name] = member.mode
            target = (destination / member.name).resolve()
            if target != destination and destination not in target.parents:
                raise SystemExit(f"archive member escapes destination: {member.name}")
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                target.chmod(member.mode & 0o777)
            elif member.issym():
                if os.path.isabs(member.linkname):
                    raise SystemExit(
                        f"archive symlink is absolute: {member.name} -> {member.linkname}"
                    )
                link_target = (target.parent / member.linkname).resolve()
                if link_target != destination and destination not in link_target.parents:
                    raise SystemExit(
                        f"archive symlink escapes destination: {member.name} -> {member.linkname}"
                    )
                target.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(member.linkname, target)
            elif member.isfile():
                source = tar.extractfile(member)
                if source is None:
                    raise SystemExit(f"cannot read archive member: {member.name}")
                target.parent.mkdir(parents=True, exist_ok=True)
                with source, target.open("wb") as output:
                    shutil.copyfileobj(source, output)
                target.chmod(member.mode & 0o777)
            else:
                raise SystemExit(f"unsupported archive member: {member.name}")
    return modes


def locked_crates(lock_text: str) -> dict[str, dict[str, str]]:
    """Read the SDK and shared Lance types from Cargo's generated lockfile."""
    crates = {}
    for block in _PACKAGE_SECTION.split(lock_text)[1:]:
        fields = {}
        for line in block.splitlines():
            match = _PACKAGE_FIELD.match(line)
            if match:
                try:
                    fields[match.group(1)] = json.loads(match.group(2))
                except json.JSONDecodeError:
                    raise SystemExit(f"invalid Cargo.lock field: {line!r}")
        name = fields.get("name")
        if name not in _SDK_CRATES:
            continue
        if name in crates:
            raise SystemExit(f"Cargo.lock has more than one {name} package")
        if fields.get("source") != CRATES_IO_SOURCE:
            raise SystemExit(f"Cargo.lock package {name} must come from crates.io")
        if not _SHA256.fullmatch(fields.get("checksum", "")):
            raise SystemExit(f"Cargo.lock package {name} has no valid registry checksum")
        try:
            parse_resolved(fields.get("version", ""))
        except ValueError as error:
            raise SystemExit(f"invalid Cargo.lock version for {name}: {error}") from error
        crates[name] = {key: fields[key] for key in ("version", "source", "checksum")}

    missing = set(_SDK_CRATES) - crates.keys()
    if missing:
        raise SystemExit(f"Cargo.lock is missing: {', '.join(sorted(missing))}")
    if not is_stable(crates["lancedb"]["version"]):
        raise SystemExit("Cargo.lock must pin a stable lancedb version")
    lance_versions = {crates[name]["version"] for name in _LANCE_CRATES}
    if len(lance_versions) != 1:
        raise SystemExit(f"Lance packages have different versions: {sorted(lance_versions)}")
    return {name: crates[name] for name in _SDK_CRATES}


def package_manifest(
    target: Target, commit: str, version: str, rust_dependencies: dict[str, dict[str, str]]
) -> dict:
    return {
        "schemaVersion": SCHEMA_VERSION,
        "name": PACKAGE_NAME,
        "version": version,
        "target": target.name,
        "rustTarget": target.triple,
        "commit": commit,
        "library": f"lib/{target.library}",
        "include": "include/lancedb.h",
        "importLibrary": f"lib/{target.import_library}" if target.import_library else None,
        "license": "LICENSE",
        "rustDependencies": rust_dependencies,
    }


def create_package(args: argparse.Namespace) -> None:
    target = target_for(args.target)
    repo_root = Path(args.repo_root).resolve()
    output_dir = Path(args.output_dir).resolve()
    library_dir = (
        Path(args.library_dir).resolve()
        if args.library_dir
        else repo_root / "target" / target.triple / "release"
    )

    required_libraries = [library_dir / target.library]
    if target.import_library:
        required_libraries.append(library_dir / target.import_library)
    for library in required_libraries:
        if not library.is_file():
            raise SystemExit(f"missing build output: {library}")

    version = package_version(repo_root)
    locked = locked_crates((repo_root / "Cargo.lock").read_text(encoding="utf-8"))
    manifest = package_manifest(target, args.commit, version, locked)
    output_dir.mkdir(parents=True, exist_ok=True)
    package_root_name = f"{PACKAGE_NAME}-{args.commit}-{target.name}"
    with tempfile.TemporaryDirectory(prefix="lancedb-c-package-") as temp:
        package_root = Path(temp) / package_root_name
        copy_file(repo_root / "LICENSE", package_root / "LICENSE", 0o644)
        header = render_header(
            (repo_root / "include" / "lancedb.h").read_bytes(), version
        )
        (package_root / "include").mkdir(parents=True, exist_ok=True)
        (package_root / "include" / "lancedb.h").write_bytes(header)
        copy_file(required_libraries[0], package_root / "lib" / target.library, 0o755)
        if target.os == "linux":
            versioned_library = f"{target.library}.{soversion(version)}"
            (package_root / "lib" / target.library).rename(
                package_root / "lib" / versioned_library
            )
            create_symlink(versioned_library, package_root / "lib" / target.library)
        if target.import_library:
            copy_file(
                required_libraries[1],
                package_root / "lib" / target.import_library,
                0o644,
            )

        write_lf(package_root / "manifest.json", json.dumps(manifest, indent=2) + "\n")

        checksummed_files = [
            path
            for path in sorted(package_root.rglob("*"))
            if path.is_file() and path.name != "SHA256SUMS"
        ]
        checksum_lines = [
            f"{sha256_file(path)}  {path.relative_to(package_root).as_posix()}"
            for path in checksummed_files
        ]
        write_lf(package_root / "SHA256SUMS", "\n".join(checksum_lines) + "\n")

        file_modes = {
            "LICENSE": 0o644,
            "include/lancedb.h": 0o644,
            "manifest.json": 0o644,
            "SHA256SUMS": 0o644,
            manifest["library"]: 0o755,
        }
        if target.os == "linux":
            file_modes[f"lib/{target.library}.{soversion(version)}"] = 0o755
            file_modes[manifest["library"]] = 0o777
        if manifest["importLibrary"]:
            file_modes[manifest["importLibrary"]] = 0o644

        archive = output_dir / f"{package_root_name}.tar.gz"
        write_deterministic_tar(package_root, archive, file_modes)

    digest = sha256_file(archive)
    checksum_file = output_dir / f"{archive.name}.sha256"
    write_lf(checksum_file, f"{digest}  {archive.name}\n")

    print(json.dumps({"archive": str(archive), "sha256": digest, "target": target.name}, indent=2))
    set_github_output(
        archive=str(archive),
        checksum=str(checksum_file),
        sha256=digest,
        target=target.name,
    )


def read_elf_arch(path: Path) -> str:
    with path.open("rb") as file:
        data = file.read(64)
    if data[:4] != b"\x7fELF" or len(data) < 20:
        raise SystemExit(f"{path} is not an ELF file")
    endian = "<" if data[5] == 1 else ">"
    machine = struct.unpack_from(endian + "H", data, 18)[0]
    return {0x3E: "x86_64", 0xB7: "aarch64"}.get(machine, f"elf-machine-0x{machine:x}")


def read_macho_arch(path: Path) -> str:
    with path.open("rb") as file:
        data = file.read(8)
    if len(data) < 8:
        raise SystemExit(f"{path} is not a Mach-O file")
    magic = struct.unpack_from("<I", data, 0)[0]
    if magic != 0xFEEDFACF:
        raise SystemExit(f"{path} is not a 64-bit little-endian Mach-O file")
    cpu = struct.unpack_from("<I", data, 4)[0]
    return {0x01000007: "x86_64", 0x0100000C: "aarch64"}.get(cpu, f"macho-cpu-0x{cpu:x}")


def read_pe_arch(path: Path) -> str:
    with path.open("rb") as file:
        data = file.read(4096)
    if data[:2] != b"MZ":
        raise SystemExit(f"{path} is not a PE file")
    pe_offset = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe_offset : pe_offset + 4] != b"PE\x00\x00":
        raise SystemExit(f"{path} has no PE signature")
    machine = struct.unpack_from("<H", data, pe_offset + 4)[0]
    return {0x8664: "x86_64", 0xAA64: "aarch64"}.get(machine, f"pe-machine-0x{machine:x}")


def binary_arch(target: Target, library: Path) -> str:
    if target.os == "linux":
        return read_elf_arch(library)
    if target.os == "darwin":
        return read_macho_arch(library)
    return read_pe_arch(library)


def run(command: list[str], env: dict | None = None, show: bool = True) -> subprocess.CompletedProcess:
    print("+ " + " ".join(command))
    completed = subprocess.run(command, text=True, capture_output=True, env=env)
    if show and completed.stdout:
        print(completed.stdout.rstrip())
    if completed.stderr:
        print(completed.stderr.rstrip(), file=sys.stderr)
    if completed.returncode != 0:
        raise SystemExit(f"command failed with exit code {completed.returncode}: {command[0]}")
    return completed


def glibc_version_key(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.removeprefix("GLIBC_").split("."))


def parse_macho_install_name(otool_output: str) -> str | None:
    lines = otool_output.splitlines()
    for index, line in enumerate(lines):
        if line.strip() != "cmd LC_ID_DYLIB":
            continue
        for candidate in lines[index + 1 : index + 12]:
            stripped = candidate.strip()
            if not stripped.startswith("name "):
                continue
            value = stripped.removeprefix("name ")
            if " (offset " in value:
                value = value.split(" (offset ", 1)[0]
            return value.strip()
        return None
    return None


def read_macho_install_name(library: Path) -> str:
    output = run(["otool", "-l", str(library)], show=False).stdout
    install_name = parse_macho_install_name(output)
    if not install_name:
        raise SystemExit(f"could not read LC_ID_DYLIB from {library}")
    return install_name


def parse_elf_soname(readelf_output: str) -> str | None:
    match = re.search(r"\(SONAME\).*\[([^]]+)\]", readelf_output)
    return match.group(1) if match else None


def read_elf_soname(library: Path) -> str:
    output = run(["readelf", "-d", str(library)], show=False).stdout
    soname = parse_elf_soname(output)
    if not soname:
        raise SystemExit(f"could not read SONAME from {library}")
    return soname


def print_runtime_dependencies(target: Target, library: Path, version: str) -> None:
    if target.os == "linux":
        expected_soname = f"{target.library}.{soversion(version)}"
        soname = read_elf_soname(library)
        print("SONAME: " + soname)
        if soname != expected_soname:
            raise SystemExit(
                f"{library} has SONAME {soname!r}, expected {expected_soname!r}"
            )
        run(["file", str(library)])
        run(["readelf", "-d", str(library)])
        ldd = run(["ldd", str(library)]).stdout
        if "not found" in ldd:
            raise SystemExit(f"{library} has unresolved runtime dependencies")
        versions = set(
            re.findall(r"GLIBC_[0-9.]+", run(["readelf", "--version-info", str(library)]).stdout)
        )
        if versions:
            print("Required GLIBC versions: " + ", ".join(sorted(versions, key=glibc_version_key)))
    elif target.os == "darwin":
        run(["file", str(library)])
        install_name = read_macho_install_name(library)
        print("Install name: " + install_name)
        if install_name != "@rpath/liblancedb.dylib":
            raise SystemExit(
                f"{library} has install name {install_name!r}, expected "
                "'@rpath/liblancedb.dylib' so the package stays relocatable"
            )
        run(["otool", "-L", str(library)])
    else:
        headers = run(["dumpbin", "/headers", str(library)], show=False).stdout
        for line in headers.splitlines():
            if "machine" in line.lower():
                print(line.strip())
        run(["dumpbin", "/dependents", str(library)])


def find_package_root(work_dir: Path, expected_name: str) -> Path:
    candidates = [path for path in work_dir.iterdir() if path.is_dir()]
    roots = [path for path in candidates if path.name == expected_name]
    if len(roots) != 1:
        raise SystemExit(f"expected package root {expected_name!r}, found {[p.name for p in candidates]}")
    return roots[0]


def read_checksum_inventory(package_root: Path) -> dict[str, str]:
    checksum_file = package_root / "SHA256SUMS"
    if not checksum_file.is_file():
        raise SystemExit("package has no SHA256SUMS")
    entries: dict[str, str] = {}
    for line_number, line in enumerate(checksum_file.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        if "  " not in line:
            raise SystemExit(f"SHA256SUMS line {line_number} is not '<sha256>  <path>'")
        expected, relative = line.split("  ", 1)
        if relative in entries:
            raise SystemExit(f"SHA256SUMS lists {relative} more than once")
        entries[relative] = expected
    return entries


def verify_checksums(package_root: Path) -> None:
    entries = read_checksum_inventory(package_root)
    expected_paths = {
        path.relative_to(package_root).as_posix()
        for path in package_root.rglob("*")
        if path.is_file() and path.name != "SHA256SUMS"
    }
    missing = sorted(expected_paths - entries.keys())
    extra = sorted(entries.keys() - expected_paths)
    if missing:
        raise SystemExit(f"SHA256SUMS is missing: {', '.join(missing)}")
    if extra:
        raise SystemExit(f"SHA256SUMS lists unexpected entries: {', '.join(extra)}")
    for relative, expected in entries.items():
        path = package_root / relative
        actual = sha256_file(path)
        if actual != expected:
            raise SystemExit(f"checksum mismatch for {relative}: {actual} != {expected}")


def consumer_environment(target: Target, package_root: Path) -> dict[str, str]:
    env = os.environ.copy()
    if target.os == "linux":
        env["LD_LIBRARY_PATH"] = (
            f"{package_root / 'lib'}{os.pathsep}{env.get('LD_LIBRARY_PATH', '')}"
        )
    elif target.os == "darwin":
        # The consumer records -rpath and the dylib records @rpath. Keep the
        # check honest by not letting an inherited override find the library.
        env.pop("DYLD_LIBRARY_PATH", None)
    return env


def build_and_run_consumer(
    target: Target,
    package_root: Path,
    source: Path,
    work_dir: Path,
    version: str,
    *,
    c17: bool = False,
) -> None:
    if not source.is_file():
        raise SystemExit(f"missing consumer source: {source}")
    name = "c17-consumer" if c17 else "package-consumer"
    uri = work_dir / f"{name}-db"
    arguments = [str(uri)] if c17 else [str(uri), version]
    if target.os in ("linux", "darwin"):
        executable = work_dir / name
        compiler = os.environ.get("CC", "cc") if c17 else os.environ.get("CXX", "c++")
        language_flags = ["-std=c17", "-Werror", "-pedantic"] if c17 else ["-std=c++17"]
        command = [
            compiler,
            *language_flags,
            "-O2",
            "-Wall",
            "-Wextra",
            f"-I{package_root / 'include'}",
            str(source),
            f"-L{package_root / 'lib'}",
            "-llancedb",
            f"-Wl,-rpath,{package_root / 'lib'}",
            "-o",
            str(executable),
        ]
        run(command)
        if target.os == "linux":
            consumer_ldd = run(["ldd", str(executable)]).stdout
            if str(package_root / "lib") not in consumer_ldd:
                raise SystemExit("the consumer does not resolve liblancedb from the package")
        run(
            [str(executable), *arguments],
            env=consumer_environment(target, package_root),
        )
    else:
        executable = work_dir / f"{name}.exe"
        language_flags = ["/std:c17", "/TC", "/WX"] if c17 else ["/std:c++17", "/EHsc"]
        object_file = work_dir / f"{name}.obj"
        command = [
            "cl",
            "/nologo",
            *language_flags,
            "/W4",
            f"/I{package_root / 'include'}",
            str(source),
            f"/Fo{object_file}",
            f"/Fe:{executable}",
            "/link",
            f"/LIBPATH:{package_root / 'lib'}",
            target.import_library,
        ]
        run(command)
        env = os.environ.copy()
        env["PATH"] = f"{package_root / 'lib'}{os.pathsep}{env.get('PATH', '')}"
        run([str(executable), *arguments], env=env)


def verify_archive_checksum(archive: Path, checksum_file: Path) -> str:
    if not checksum_file.is_file():
        raise SystemExit(f"missing archive checksum: {checksum_file}")
    checksum_fields = checksum_file.read_text(encoding="utf-8").split()
    if len(checksum_fields) != 2:
        raise SystemExit(f"invalid archive checksum file: {checksum_file}")
    expected_digest, checksum_name = checksum_fields
    if checksum_name != archive.name:
        raise SystemExit(
            f"archive checksum names {checksum_name!r}, expected {archive.name!r}"
        )
    actual_digest = sha256_file(archive)
    if actual_digest != expected_digest:
        raise SystemExit(f"archive checksum mismatch: {actual_digest} != {expected_digest}")
    return actual_digest


def verify_package(args: argparse.Namespace) -> None:
    target = target_for(args.target)
    repo_root = Path(args.repo_root).resolve()
    archive = Path(args.archive).resolve()
    if not archive.is_file():
        raise SystemExit(f"missing archive: {archive}")

    actual_digest = verify_archive_checksum(archive, Path(args.checksum).resolve())
    print(f"Archive SHA256: {actual_digest}")

    with tempfile.TemporaryDirectory(prefix="lancedb-c-verify-") as temp:
        work_dir = Path(temp)
        extract_tar(archive, work_dir)
        package_root_name = f"{PACKAGE_NAME}-{args.commit}-{target.name}"
        package_root = find_package_root(work_dir, package_root_name)

        manifest_path = package_root / "manifest.json"
        if not manifest_path.is_file():
            raise SystemExit("package has no manifest.json")
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        locked = locked_crates((repo_root / "Cargo.lock").read_text(encoding="utf-8"))
        expected = package_manifest(target, args.commit, package_version(repo_root), locked)
        if manifest != expected:
            raise SystemExit(f"manifest mismatch:\n{json.dumps(manifest, indent=2)}\n!=\n{json.dumps(expected, indent=2)}")

        for relative in [manifest["library"], manifest["include"], manifest["license"]]:
            if not (package_root / relative).is_file():
                raise SystemExit(f"manifest entry is missing: {relative}")
        if target.os == "linux":
            library_path = package_root / manifest["library"]
            expected_alias = f"{target.library}.{soversion(manifest['version'])}"
            if not library_path.is_symlink():
                raise SystemExit(f"packaged library is not a link: {manifest['library']}")
            link_target = os.readlink(library_path)
            if os.path.isabs(link_target) or link_target != expected_alias:
                raise SystemExit(
                    f"packaged library link {link_target!r} does not match "
                    f"the relative SONAME name {expected_alias!r}"
                )
            if not (library_path.parent / link_target).is_file():
                raise SystemExit(f"packaged library link target is missing: {link_target}")
        if manifest["importLibrary"] and not (package_root / manifest["importLibrary"]).is_file():
            raise SystemExit(f"manifest import library is missing: {manifest['importLibrary']}")

        package_header = package_root / manifest["include"]
        expected_header = render_header(
            (repo_root / "include" / "lancedb.h").read_bytes(), manifest["version"]
        )
        if package_header.read_bytes() != expected_header:
            raise SystemExit(
                "packaged lancedb.h is not the rendered header for its manifest version"
            )

        verify_checksums(package_root)

        library = package_root / manifest["library"]
        actual_arch = binary_arch(target, library)
        if actual_arch != target.arch:
            raise SystemExit(f"library architecture is {actual_arch}, expected {target.arch}")
        print(f"Library architecture: {actual_arch}")

        print_runtime_dependencies(target, library, manifest["version"])
        import_library = (
            package_root / manifest["importLibrary"]
            if manifest["importLibrary"]
            else None
        )
        verify_library(
            library,
            package_header,
            target.os,
            manifest["version"],
            import_library,
        )
        consumer_source = Path(args.consumer_source)
        if not consumer_source.is_absolute():
            consumer_source = repo_root / consumer_source
        build_and_run_consumer(
            target, package_root, consumer_source.resolve(), work_dir, manifest["version"]
        )
        build_and_run_consumer(
            target, package_root, repo_root / "tests/c17_consumer.c", work_dir,
            manifest["version"], c17=True,
        )

    print(f"package verification OK: target={target.name}")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    create = subparsers.add_parser("create", help="create a package from a cargo build")
    create.add_argument("--target", required=True)
    create.add_argument("--commit", required=True)
    create.add_argument("--repo-root", default=".")
    create.add_argument("--library-dir", help="defaults to target/<triple>/release")
    create.add_argument("--output-dir", required=True)

    verify = subparsers.add_parser("verify", help="verify an unpacked package with a real consumer")
    verify.add_argument("--target", required=True)
    verify.add_argument("--commit", required=True)
    verify.add_argument("--repo-root", default=".")
    verify.add_argument("--archive", required=True)
    verify.add_argument("--checksum", required=True)
    verify.add_argument(
        "--consumer-source", default="tests/package_consumer.cpp"
    )
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if args.command == "create":
        create_package(args)
    else:
        verify_package(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
