#!/usr/bin/env python3
"""Verify a macOS release archive built outside the hosted matrix job.

scripts/fork-release-mac-fallback.sh builds the macOS archive on a maintainer
Mac with scripts/shake-local-install.sh --ci-identity, which writes a receipt
next to the archive and symbols. fork-release.yml (and the fallback script,
before it uploads anything) runs this check so the published files are bound
to the release commit and to the failed run attempt's CI identity.

Checked from the files themselves, independent of the receipt:
  - the receipt's SHA-256 is the one the maintainer dispatched;
  - the archive and symbols SHA-256 match the receipt;
  - bin/codex and bin/codex-code-mode-host are arm64 Mach-O executables whose
    LC_UUID matches the DWARF file in the symbols archive, and whose bytes
    match the receipt;
  - bin/codex embeds the exact release tag and source commit.
Checked from the receipt (reported by the Mac that ran the binary):
  - commit, version, tag, build revision, target, profile, split debuginfo;
  - `codex --version` / `codex -V` output, as fork-release-build.sh
    verify-version expects it on the hosted runner;
  - rustc from codex-rs/rust-toolchain.toml at the release commit;
  - a source tree with only the version stamp applied;
  - the unpacked package reporting the same version (package_smoke);
  - the offline savings estimator test the hosted build job runs.
With --reference-archive (the same attempt's hosted x86_64 Linux archive), the
macOS archive must have exactly the hosted package layout: the same paths,
file types and symlink targets, without the Linux-only bundled bwrap.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import tarfile

TARGET = "aarch64-apple-darwin"
BINARIES = ("codex", "codex-code-mode-host")
MH_MAGIC_64 = 0xFEEDFACF
CPU_TYPE_ARM64 = 0x0100000C
MH_EXECUTE = 0x2
MH_DSYM = 0xA
LC_UUID = 0x1B
ALLOWED_CHANGES = {" M codex-rs/Cargo.toml", " M codex-rs/Cargo.lock"}
# Paths the hosted Linux package has and the macOS package does not.
LINUX_ONLY_PATHS = {"codex-resources/bwrap"}
CI_TAG = re.compile(
    r"^local-features-v[0-9]+\.[0-9]+\.[0-9]+-main-r[0-9]{14}\.[0-9a-f]{52}$"
)


class VerifyError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise VerifyError(message)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def macho_uuid(data, filetype, label):
    require(len(data) >= 32, f"{label} is not a Mach-O file")
    magic, cputype, _, actual_type, ncmds, sizeofcmds = struct.unpack_from(
        "<IIIIII", data
    )
    require(magic == MH_MAGIC_64, f"{label} is not a 64-bit Mach-O file")
    require(cputype == CPU_TYPE_ARM64, f"{label} is not an arm64 Mach-O file")
    require(actual_type == filetype, f"{label} has Mach-O file type {actual_type}")
    offset = 32
    end = offset + sizeofcmds
    require(end <= len(data), f"{label} load commands are truncated")
    for _ in range(ncmds):
        require(offset + 8 <= end, f"{label} load commands are truncated")
        cmd, cmdsize = struct.unpack_from("<II", data, offset)
        require(
            cmdsize >= 8 and offset + cmdsize <= end, f"{label} has a bad load command"
        )
        if cmd == LC_UUID:
            require(cmdsize >= 24, f"{label} has a short LC_UUID")
            return data[offset + 8 : offset + 24].hex()
        offset += cmdsize
    raise VerifyError(f"{label} has no LC_UUID")


def read_members(path, names, label):
    found = {}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            if member.name in names:
                require(member.isfile(), f"{label} {member.name} is not a regular file")
                require(member.name not in found, f"{label} repeats {member.name}")
                found[member.name] = archive.extractfile(member).read()
    missing = sorted(set(names) - set(found))
    require(not missing, f"{label} is missing {', '.join(missing)}")
    return found


def dwarf_files(path, label):
    """Return {binary: DWARF bytes}; each dSYM holds exactly one DWARF file.

    rustc names it after the crate with a hash suffix (for example
    DWARF/codex-98c37855c43a63df), so only its directory is fixed.
    """
    prefixes = {
        name: f"codex-symbols-{TARGET}/{name}.dSYM/Contents/Resources/DWARF/"
        for name in BINARIES
    }
    found = {name: [] for name in BINARIES}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            for name, prefix in prefixes.items():
                rest = member.name[len(prefix) :]
                if member.name.startswith(prefix) and rest and "/" not in rest:
                    require(
                        member.isfile(), f"{label} {member.name} is not a regular file"
                    )
                    found[name].append(archive.extractfile(member).read())
    for name, files in found.items():
        require(
            len(files) == 1,
            f"{label} has {len(files)} DWARF files for {name}, expected exactly one",
        )
    return {name: files[0] for name, files in found.items()}


def layout(path):
    """Map each archive path to its type (and symlink target)."""
    entries = {}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            name = member.name.removeprefix("./").rstrip("/")
            if not name or name == ".":
                continue
            if member.isdir():
                kind = ("dir",)
            elif member.issym():
                kind = ("symlink", member.linkname)
            elif member.isfile():
                kind = ("file",)
            else:
                kind = ("other",)
            require(name not in entries, f"{path} repeats {name}")
            entries[name] = kind
    return entries


def verify_layout(package_path, reference_path):
    actual = layout(package_path)
    expected = {
        name: kind
        for name, kind in layout(reference_path).items()
        if name not in LINUX_ONLY_PATHS
    }
    missing = sorted(set(expected) - set(actual))
    extra = sorted(set(actual) - set(expected))
    differs = sorted(
        name for name in set(actual) & set(expected) if actual[name] != expected[name]
    )
    require(
        not (missing or extra or differs),
        "macOS archive layout differs from the hosted package: "
        f"missing {missing}, unexpected {extra}, different type or target {differs}",
    )


def toolchain_channel(repo_root):
    text = (Path(repo_root) / "codex-rs" / "rust-toolchain.toml").read_text()
    match = re.search(r'^channel\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"\s*$', text, re.M)
    require(match is not None, "codex-rs/rust-toolchain.toml has no exact channel")
    return match.group(1)


def shake_version(repo_root):
    text = (Path(repo_root) / "codex-rs" / "tui" / "src" / "fork_update.rs").read_text()
    match = re.search(
        r'^\s*pub\(crate\) const SHAKE_FEATURE_VERSION: &str = "([^"]*)";$', text, re.M
    )
    require(match is not None, "SHAKE_FEATURE_VERSION not found at the release commit")
    return match.group(1)


def verify(args):
    dist = Path(args.dist)
    receipt_path = dist / f"fork-release-receipt-{TARGET}.json"
    package_path = dist / f"codex-{TARGET}.tar.gz"
    symbols_path = dist / f"codex-symbols-{TARGET}.tar.gz"
    receipt_bytes = receipt_path.read_bytes()
    require(
        re.fullmatch(r"[0-9a-f]{64}", args.receipt_sha256 or ""),
        "the receipt SHA-256 must be 64 lowercase hex digits",
    )
    require(
        sha256(receipt_bytes) == args.receipt_sha256,
        "receipt SHA-256 does not match the dispatched value",
    )
    receipt = json.loads(receipt_bytes)
    require(isinstance(receipt, dict), "receipt is not a JSON object")
    require(
        CI_TAG.fullmatch(args.release_tag), "release tag is not a CI build identity"
    )

    expected_version = [
        f"codex-cli {args.source_version}",
        f"Shake feature version: {shake_version(args.repo_root)}",
        f"CLI build: {args.build_revision}",
        f"Source commit: {args.release_sha}",
        f"Release tag: {args.release_tag}",
    ]
    expected = {
        "schema": 1,
        "source_sha": args.release_sha,
        "release_tag": args.release_tag,
        "build_revision": args.build_revision,
        "source_version": args.source_version,
        "target": TARGET,
        "build_profile": "release",
        "split_debuginfo": "packed",
        "cli_version": expected_version,
        "cli_short_version": f"codex-cli {args.source_version}",
        "package_smoke": "pass",
        "estimator_test": "pass",
    }
    for key, value in expected.items():
        require(
            receipt.get(key) == value,
            f"receipt {key} is {receipt.get(key)!r}, expected {value!r}",
        )
    rustc = f"rustc {toolchain_channel(args.repo_root)} "
    require(
        isinstance(receipt.get("rustc"), str) and receipt["rustc"].startswith(rustc),
        f"receipt rustc is {receipt.get('rustc')!r}, expected {rustc.strip()}",
    )
    changes = receipt.get("source_worktree_changes")
    require(
        isinstance(changes, list)
        and set(changes) <= ALLOWED_CHANGES
        and len(set(changes)) == len(changes),
        f"receipt source tree has changes beyond the version stamp: {changes!r}",
    )

    require(
        sha256(package_path.read_bytes()) == receipt.get("package_sha256"),
        "archive SHA-256 does not match the receipt",
    )
    require(
        sha256(symbols_path.read_bytes()) == receipt.get("symbols_sha256"),
        "symbols SHA-256 does not match the receipt",
    )

    if args.reference_archive:
        verify_layout(package_path, args.reference_archive)
    package = read_members(
        package_path, {f"bin/{name}" for name in BINARIES}, "archive"
    )
    symbols = dwarf_files(symbols_path, "symbols archive")
    for name in BINARIES:
        binary = package[f"bin/{name}"]
        key = name.replace("-", "_")
        require(
            sha256(binary) == receipt.get(f"{key}_sha256"),
            f"bin/{name} SHA-256 does not match the receipt",
        )
        binary_uuid = macho_uuid(binary, MH_EXECUTE, f"bin/{name}")
        dwarf = symbols[name]
        dsym_uuid = macho_uuid(dwarf, MH_DSYM, f"{name}.dSYM")
        require(
            binary_uuid == dsym_uuid, f"bin/{name} and its dSYM have different UUIDs"
        )
    codex = package["bin/codex"]
    for needle in (args.release_tag, args.release_sha):
        require(needle.encode() in codex, f"bin/codex does not embed {needle}")
    print(f"verified macOS archive for {args.release_tag}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dist", required=True)
    parser.add_argument(
        "--repo-root", required=True, help="checkout of the release commit"
    )
    parser.add_argument("--release-sha", required=True)
    parser.add_argument("--release-tag", required=True)
    parser.add_argument("--source-version", required=True)
    parser.add_argument("--build-revision", required=True)
    parser.add_argument("--receipt-sha256", required=True)
    parser.add_argument(
        "--reference-archive",
        help="hosted x86_64 Linux archive from the same attempt, for the layout check",
    )
    args = parser.parse_args()
    try:
        verify(args)
    except (VerifyError, OSError, ValueError, tarfile.TarError, struct.error) as error:
        raise SystemExit(f"fork-release mac verify: {error}") from error


if __name__ == "__main__":
    main()
