#!/usr/bin/env python3
"""Installed-artifact managed daemon smoke test for fork-release archives.

Consumes an already-built `codex-<target>.tar.gz` fork release archive without
triggering another Rust build, installs it into an isolated temporary prefix
matching `install.sh`'s canonical layout, verifies `codex-package.json` and
required executables/resources, starts the managed daemon against a clean
`CODEX_HOME`, verifies readiness and fork identity, and cleanly stops only its
owned daemon with guaranteed cleanup on failure or timeout.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from typing import Any


# Keep the Unix control socket path safely under macOS's 104-byte (and Linux's
# 108-byte) sun_path limit.
MAX_UDS_PATH_BYTES = 100
MAX_DIAGNOSTIC_BYTES = 256 * 1024
DEFAULT_TIMEOUT_SECONDS = 90.0
DEFAULT_STOP_TIMEOUT_SECONDS = 25.0
STEP_COMMAND_CAP_SECONDS = 20.0

SCRUB_ENV_PREFIXES = ("CODEX_", "OPENAI_")
SCRUB_ENV_EXACT = {
    "ANTHROPIC_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_CONFIG_FILE",
    "AWS_PROFILE",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SHARED_CREDENTIALS_FILE",
}


class SmokeError(RuntimeError):
    def __init__(self, phase: str, message: str) -> None:
        super().__init__(f"[{phase}] {message}")
        self.phase = phase
        self.message = message


class _SignalAbort(BaseException):
    def __init__(self, signum: int) -> None:
        super().__init__(f"aborted by signal {signum}")
        self.signum = signum


@dataclass
class CommandRecord:
    name: str
    argv: list[str]
    returncode: int | None
    duration_seconds: float
    stdout: str
    stderr: str
    timed_out: bool = False


def _truncate_text(text: str, limit: int = MAX_DIAGNOSTIC_BYTES) -> str:
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= limit:
        return text
    tail = encoded[-limit:].decode("utf-8", errors="replace")
    return f"... [truncated to last {limit} bytes]\n{tail}"


def _is_executable_file(path: Path) -> bool:
    try:
        info = path.stat()
    except OSError:
        return False
    return stat.S_ISREG(info.st_mode) and bool(info.st_mode & 0o111)


def _normalize_tar_path(name: str) -> Path:
    stripped = name.strip()
    if stripped.startswith("/"):
        raise SmokeError("extract", f"archive member uses absolute path: {name!r}")
    parts = [part for part in stripped.split("/") if part not in ("", ".")]
    if any(part == ".." for part in parts):
        raise SmokeError("extract", f"archive member escapes root: {name!r}")
    return Path(*parts) if parts else Path(".")


def extract_archive_safely(archive_path: Path, dest_dir: Path) -> None:
    if not archive_path.is_file() or archive_path.stat().st_size == 0:
        raise SmokeError("extract", f"archive is missing or empty: {archive_path}")
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    try:
        with tarfile.open(archive_path, "r:gz") as archive:
            members = archive.getmembers()
            if not members:
                raise SmokeError("extract", f"archive has no entries: {archive_path}")
            for member in members:
                if (
                    member.isdev()
                    or member.isfifo()
                    or member.ischr()
                    or member.isblk()
                ):
                    raise SmokeError(
                        "extract",
                        f"archive contains unsupported special entry: {member.name!r}",
                    )
                rel_path = _normalize_tar_path(member.name)
                target_path = (dest_resolved / rel_path).resolve(strict=False)
                if (
                    target_path != dest_resolved
                    and dest_resolved not in target_path.parents
                ):
                    raise SmokeError(
                        "extract",
                        f"archive entry resolves outside root: {member.name!r}",
                    )
                if member.issym():
                    if os.path.isabs(member.linkname):
                        raise SmokeError(
                            "extract",
                            f"archive symlink uses absolute target: {member.name!r} -> {member.linkname!r}",
                        )
                    link_target = (target_path.parent / member.linkname).resolve(
                        strict=False
                    )
                    if (
                        link_target != dest_resolved
                        and dest_resolved not in link_target.parents
                    ):
                        raise SmokeError(
                            "extract",
                            f"archive symlink escapes root: {member.name!r} -> {member.linkname!r}",
                        )
                elif member.islnk():
                    link_rel = _normalize_tar_path(member.linkname)
                    link_target = (dest_resolved / link_rel).resolve(strict=False)
                    if (
                        link_target != dest_resolved
                        and dest_resolved not in link_target.parents
                    ):
                        raise SmokeError(
                            "extract",
                            f"archive hardlink escapes root: {member.name!r} -> {member.linkname!r}",
                        )
            try:
                archive.extractall(dest_resolved, filter="tar")
            except TypeError:
                archive.extractall(dest_resolved)
    except SmokeError:
        raise
    except (OSError, tarfile.TarError) as error:
        raise SmokeError(
            "extract", f"failed to extract {archive_path}: {error}"
        ) from error

    if sys.platform == "darwin" and shutil.which("xattr"):
        try:
            subprocess.run(
                ["xattr", "-dr", "com.apple.quarantine", str(dest_resolved)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
                timeout=10,
            )
        except (OSError, subprocess.SubprocessError):
            pass


def verify_package_layout(
    install_dir: Path, *, expected_version: str, expected_target: str
) -> dict[str, Any]:
    metadata_path = install_dir / "codex-package.json"
    if not metadata_path.is_file() or metadata_path.is_symlink():
        raise SmokeError("layout", "missing regular file codex-package.json")
    try:
        metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SmokeError("layout", f"invalid codex-package.json: {error}") from error
    if not isinstance(metadata, dict):
        raise SmokeError("layout", "codex-package.json must be a JSON object")

    expected_fields = {
        "layoutVersion": 1,
        "version": expected_version,
        "target": expected_target,
        "variant": "codex",
        "entrypoint": "bin/codex",
        "resourcesDir": "codex-resources",
        "pathDir": "codex-path",
    }
    for key, expected in expected_fields.items():
        actual = metadata.get(key)
        if actual != expected:
            raise SmokeError(
                "layout",
                f"codex-package.json field {key!r} is {actual!r}, expected {expected!r}",
            )

    for rel_dir in ("bin", "codex-path", "codex-resources"):
        dir_path = install_dir / rel_dir
        if not dir_path.is_dir() or dir_path.is_symlink():
            raise SmokeError("layout", f"missing package directory: {rel_dir}")

    required_execs = [
        "bin/codex",
        "bin/codex-code-mode-host",
        "codex-path/rg",
    ]
    exec_server = metadata.get("execServer")
    if exec_server is not None:
        if not isinstance(exec_server, str) or not exec_server:
            raise SmokeError(
                "layout",
                f"invalid execServer field in codex-package.json: {exec_server!r}",
            )
        exec_path = (install_dir / exec_server).resolve(strict=False)
        if install_dir.resolve() not in exec_path.parents:
            raise SmokeError(
                "layout", f"execServer path escapes package root: {exec_server!r}"
            )
        required_execs.append(exec_server)
    if "linux" in expected_target:
        required_execs.append("codex-resources/bwrap")

    for rel_exec in required_execs:
        exec_path = install_dir / rel_exec
        if not _is_executable_file(exec_path):
            raise SmokeError(
                "layout",
                f"required package executable missing or not executable: {rel_exec}",
            )

    for symlink_name, expected_link in (
        ("codex", "bin/codex"),
        ("codex-code-mode-host", "bin/codex-code-mode-host"),
    ):
        link_path = install_dir / symlink_name
        if not link_path.is_symlink():
            raise SmokeError("layout", f"expected root symlink {symlink_name}")
        actual_link = os.readlink(link_path)
        if actual_link != expected_link:
            raise SmokeError(
                "layout",
                f"root symlink {symlink_name} points to {actual_link!r}, expected {expected_link!r}",
            )

    return metadata


def activate_installed_layout(
    *, shake_home: Path, bin_dir: Path, release_tag: str
) -> Path:
    current_link = shake_home / "current"
    if current_link.exists() or current_link.is_symlink():
        current_link.unlink()
    current_link.symlink_to(release_tag)

    bin_dir.mkdir(parents=True, exist_ok=True)
    wrapper = bin_dir / "codex-shake"
    wrapper.write_text(
        "\n".join(
            [
                "#!/bin/sh",
                f"CODEX_SHAKE_HOME={shlex.quote(str(shake_home))}",
                f"CODEX_SHAKE_BIN_DIR={shlex.quote(str(bin_dir))}",
                "export CODEX_SHAKE_HOME CODEX_SHAKE_BIN_DIR",
                f"dir={shlex.quote(str(current_link))}",
                'PATH="$dir:$PATH" exec "$dir/codex" "$@"',
                "",
            ]
        ),
        encoding="utf-8",
    )
    wrapper.chmod(0o755)
    return wrapper


def build_isolated_env(
    *,
    home_dir: Path,
    codex_home: Path,
    shake_home: Path,
    bin_dir: Path,
    tmp_dir: Path,
) -> dict[str, str]:
    env: dict[str, str] = {}
    for key, value in os.environ.items():
        if key in SCRUB_ENV_EXACT or key.startswith(SCRUB_ENV_PREFIXES):
            continue
        env[key] = value
    path_value = env.get("PATH", "/usr/bin:/bin")
    env["PATH"] = f"{bin_dir}:{path_value}"
    env["HOME"] = str(home_dir)
    env["CODEX_HOME"] = str(codex_home)
    env["CODEX_SQLITE_HOME"] = str(codex_home)
    env["CODEX_SHAKE_HOME"] = str(shake_home)
    env["CODEX_SHAKE_BIN_DIR"] = str(bin_dir)
    env["TMPDIR"] = str(tmp_dir)
    env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
    env["XDG_DATA_HOME"] = str(home_dir / ".local" / "share")
    env["XDG_STATE_HOME"] = str(home_dir / ".local" / "state")
    env["XDG_CACHE_HOME"] = str(home_dir / ".cache")
    return env


def run_command(
    name: str,
    argv: list[str],
    *,
    env: dict[str, str],
    cwd: Path,
    timeout: float,
    records: list[CommandRecord],
    phase: str,
    allow_failure: bool = False,
) -> CommandRecord:
    started = time.monotonic()
    try:
        completed = subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=max(0.1, timeout),
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        duration = round(time.monotonic() - started, 3)
        stdout = (
            error.stdout.decode("utf-8", errors="replace")
            if isinstance(error.stdout, bytes)
            else (error.stdout or "")
        )
        stderr = (
            error.stderr.decode("utf-8", errors="replace")
            if isinstance(error.stderr, bytes)
            else (error.stderr or "")
        )
        record = CommandRecord(
            name=name,
            argv=argv,
            returncode=None,
            duration_seconds=duration,
            stdout=_truncate_text(stdout),
            stderr=_truncate_text(stderr),
            timed_out=True,
        )
        records.append(record)
        raise SmokeError(
            phase, f"{name} timed out after {timeout:.1f}s: {' '.join(argv)}"
        ) from error
    except OSError as error:
        duration = round(time.monotonic() - started, 3)
        record = CommandRecord(
            name=name,
            argv=argv,
            returncode=None,
            duration_seconds=duration,
            stdout="",
            stderr=str(error),
            timed_out=False,
        )
        records.append(record)
        raise SmokeError(phase, f"failed to run {name}: {error}") from error

    duration = round(time.monotonic() - started, 3)
    record = CommandRecord(
        name=name,
        argv=argv,
        returncode=completed.returncode,
        duration_seconds=duration,
        stdout=_truncate_text(completed.stdout),
        stderr=_truncate_text(completed.stderr),
        timed_out=False,
    )
    records.append(record)
    if completed.returncode != 0 and not allow_failure:
        raise SmokeError(
            phase,
            f"{name} exited with status {completed.returncode}: "
            f"stderr={record.stderr.strip()!r} stdout={record.stdout.strip()!r}",
        )
    return record


def parse_json_output(phase: str, label: str, text: str) -> dict[str, Any]:
    try:
        parsed = json.loads(text)
    except ValueError as error:
        raise SmokeError(
            phase, f"{label} did not emit valid JSON: {error}; stdout={text!r}"
        ) from error
    if not isinstance(parsed, dict):
        raise SmokeError(phase, f"{label} JSON was not an object: {parsed!r}")
    return parsed


def verify_version_identity(
    phase: str,
    label: str,
    version_stdout: str,
    *,
    expected_version: str,
    expected_release_tag: str,
    expected_source_sha: str,
    expected_build_revision: str | None,
) -> list[str]:
    lines = [line.strip() for line in version_stdout.splitlines() if line.strip()]
    expected_first = f"codex-cli {expected_version}"
    if not lines or lines[0] != expected_first:
        raise SmokeError(
            phase,
            f"{label} reported first line {lines[0] if lines else '<empty>'!r}, expected {expected_first!r}",
        )
    required_lines = [
        f"Source commit: {expected_source_sha}",
        f"Release tag: {expected_release_tag}",
    ]
    if expected_build_revision:
        required_lines.append(f"CLI build: {expected_build_revision}")
    for required in required_lines:
        if required not in lines:
            raise SmokeError(
                phase,
                f"{label} missing {required!r}; reported lines: {lines!r}",
            )
    return lines


def read_pid_file(pid_path: Path) -> int | None:
    if not pid_path.is_file() or pid_path.is_symlink():
        return None
    try:
        data = json.loads(pid_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    pid = data.get("pid") if isinstance(data, dict) else None
    if isinstance(pid, int) and not isinstance(pid, bool) and pid > 1:
        return pid
    return None


def pid_is_alive(pid: int) -> bool:
    if pid <= 1:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    # Treat zombie processes as exited so cleanup does not falsely fail on a
    # not-yet-reaped child.
    proc_stat = Path(f"/proc/{pid}/stat")
    if proc_stat.is_file():
        try:
            text = proc_stat.read_text(encoding="utf-8", errors="replace")
            rparen = text.rfind(")")
            if rparen != -1:
                fields = text[rparen + 2 :].split()
                if fields and fields[0] == "Z":
                    return False
        except OSError:
            pass
        return True
    try:
        completed = subprocess.run(
            ["ps", "-p", str(pid), "-o", "state="],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=5,
            check=False,
        )
        if completed.returncode != 0:
            return False
        state = completed.stdout.strip()
        if not state or state.startswith("Z"):
            return False
    except (OSError, subprocess.SubprocessError):
        pass
    return True


def pid_belongs_to_workspace(pid: int, temp_root: Path, codex_home: Path) -> bool:
    root_marker = str(temp_root.resolve())
    home_marker = f"CODEX_HOME={codex_home.resolve()}"

    proc_dir = Path(f"/proc/{pid}")
    if proc_dir.is_dir():
        for name in ("cmdline", "environ"):
            try:
                raw = (proc_dir / name).read_bytes()
            except OSError:
                continue
            decoded = raw.decode("utf-8", errors="replace")
            if root_marker in decoded or home_marker in decoded:
                return True
        try:
            cwd_target = os.readlink(proc_dir / "cwd")
            if root_marker in cwd_target:
                return True
        except OSError:
            pass
        return False

    try:
        completed = subprocess.run(
            ["ps", "-ww", "-p", str(pid), "-o", "command="],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=5,
            check=False,
        )
        if completed.returncode == 0 and root_marker in completed.stdout:
            return True
    except (OSError, subprocess.SubprocessError):
        pass
    return False


def wait_for_pid_exit(pid: int, timeout: float) -> bool:
    deadline = time.monotonic() + max(0.0, timeout)
    while time.monotonic() < deadline:
        if not pid_is_alive(pid):
            return True
        time.sleep(0.05)
    return not pid_is_alive(pid)


def terminate_owned_pid(
    pid: int, temp_root: Path, codex_home: Path, actions: list[str]
) -> None:
    if not pid_is_alive(pid):
        return
    if not pid_belongs_to_workspace(pid, temp_root, codex_home):
        actions.append(
            f"skip pid {pid}: process does not match isolated workspace {temp_root}"
        )
        return
    try:
        os.kill(pid, signal.SIGTERM)
        actions.append(f"sent SIGTERM to owned pid {pid}")
    except ProcessLookupError:
        return
    except OSError as error:
        actions.append(f"failed SIGTERM on pid {pid}: {error}")
        return
    if wait_for_pid_exit(pid, 5.0):
        actions.append(f"owned pid {pid} exited after SIGTERM")
        return
    if not pid_belongs_to_workspace(pid, temp_root, codex_home):
        actions.append(
            f"skip SIGKILL on pid {pid}: workspace ownership no longer matches"
        )
        return
    try:
        os.kill(pid, signal.SIGKILL)
        actions.append(f"sent SIGKILL to owned pid {pid}")
    except ProcessLookupError:
        return
    except OSError as error:
        actions.append(f"failed SIGKILL on pid {pid}: {error}")
        return
    if wait_for_pid_exit(pid, 2.0):
        actions.append(f"owned pid {pid} exited after SIGKILL")
    else:
        actions.append(f"warning: owned pid {pid} still alive after SIGKILL")


def write_bounded_file(dest: Path, src: Path) -> None:
    try:
        data = src.read_bytes()
    except OSError:
        return
    if len(data) > MAX_DIAGNOSTIC_BYTES:
        header = f"... [truncated to last {MAX_DIAGNOSTIC_BYTES} bytes]\n".encode(
            "utf-8"
        )
        data = header + data[-MAX_DIAGNOSTIC_BYTES:]
    dest.write_bytes(data)


def write_failure_diagnostics(
    diagnostics_dir: Path,
    *,
    summary: dict[str, Any],
    temp_root: Path,
    codex_home: Path,
) -> None:
    diagnostics_dir.mkdir(parents=True, exist_ok=True)
    (diagnostics_dir / "summary.json").write_text(
        json.dumps(summary, indent=2) + "\n", encoding="utf-8"
    )
    daemon_state = codex_home / "app-server-daemon"
    for filename in (
        "daemon.stderr.log",
        "daemon-updater.stderr.log",
        "daemon.pid",
        "daemon-updater.pid",
        "settings.json",
    ):
        src = daemon_state / filename
        if src.is_file() and not src.is_symlink():
            write_bounded_file(diagnostics_dir / filename, src)

    tree_lines: list[str] = []
    for root, dirs, files in os.walk(temp_root):
        dirs.sort()
        files.sort()
        rel_root = Path(root).relative_to(temp_root)
        for name in dirs:
            path = Path(root) / name
            suffix = f" -> {os.readlink(path)}" if path.is_symlink() else "/"
            tree_lines.append(f"{(rel_root / name).as_posix()}{suffix}")
        for name in files:
            path = Path(root) / name
            suffix = f" -> {os.readlink(path)}" if path.is_symlink() else ""
            tree_lines.append(f"{(rel_root / name).as_posix()}{suffix}")
        if len(tree_lines) >= 500:
            tree_lines.append("... [truncated]")
            break
    (diagnostics_dir / "workspace-tree.txt").write_text(
        "\n".join(tree_lines) + "\n", encoding="utf-8"
    )


def choose_temp_base(override: Path | None) -> Path:
    if override is not None:
        override.mkdir(parents=True, exist_ok=True)
        return override.resolve()
    posix_tmp = Path("/tmp")
    if os.name == "posix" and posix_tmp.is_dir() and os.access(posix_tmp, os.W_OK):
        return posix_tmp.resolve()
    return Path(tempfile.gettempdir()).resolve()


def run_smoke(args: argparse.Namespace) -> dict[str, Any]:
    if args.timeout_seconds <= 0:
        raise SmokeError("args", "--timeout-seconds must be positive")
    if args.stop_timeout_seconds <= 0:
        raise SmokeError("args", "--stop-timeout-seconds must be positive")
    if (
        not args.release_tag
        or "/" in args.release_tag
        or "\\" in args.release_tag
        or args.release_tag in (".", "..")
    ):
        raise SmokeError("args", f"invalid --release-tag: {args.release_tag!r}")

    temp_base = choose_temp_base(args.temp_base)
    temp_root = Path(tempfile.mkdtemp(prefix="cdx-smk-", dir=str(temp_base))).resolve()
    home_dir = temp_root / "h"
    codex_home = temp_root / "c"
    shake_home = temp_root / "i"
    bin_dir = temp_root / "b"
    tmp_dir = temp_root / "t"
    for directory in (home_dir, codex_home, shake_home, bin_dir, tmp_dir):
        directory.mkdir(parents=True, exist_ok=True)

    expected_socket = codex_home / "app-server-control" / "app-server-control.sock"
    socket_bytes = len(os.fsencode(expected_socket))
    if socket_bytes >= MAX_UDS_PATH_BYTES:
        shutil.rmtree(temp_root, ignore_errors=True)
        raise SmokeError(
            "setup",
            f"isolated control socket path is {socket_bytes} bytes (>= {MAX_UDS_PATH_BYTES}): {expected_socket}",
        )

    deadline = time.monotonic() + args.timeout_seconds

    def remaining(cap: float = STEP_COMMAND_CAP_SECONDS) -> float:
        left = deadline - time.monotonic()
        if left <= 0:
            raise SmokeError(
                "timeout",
                f"smoke exceeded overall timeout of {args.timeout_seconds:.1f}s",
            )
        return min(cap, left)

    records: list[CommandRecord] = []
    cleanup_actions: list[str] = []
    summary: dict[str, Any] = {
        "status": "running",
        "archive": str(args.archive),
        "target": args.target,
        "version": args.version,
        "release_tag": args.release_tag,
        "source_sha": args.source_sha,
        "build_revision": args.build_revision,
        "temp_root": str(temp_root),
        "codex_home": str(codex_home),
        "expected_socket": str(expected_socket),
        "cli_identity": [],
        "managed_identity": [],
        "daemon_pid": None,
        "managed_codex_path": None,
        "cleanup_actions": cleanup_actions,
        "commands": [],
        "error": None,
    }

    wrapper: Path | None = None
    env = build_isolated_env(
        home_dir=home_dir,
        codex_home=codex_home,
        shake_home=shake_home,
        bin_dir=bin_dir,
        tmp_dir=tmp_dir,
    )
    daemon_touched = False
    daemon_stopped_cleanly = False
    tracked_pids: set[int] = set()

    def _on_signal(signum: int, _frame: Any) -> None:
        raise _SignalAbort(signum)

    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)
    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)

    try:
        install_dir = shake_home / args.release_tag
        extract_archive_safely(args.archive, install_dir)
        metadata = verify_package_layout(
            install_dir,
            expected_version=args.version,
            expected_target=args.target,
        )
        summary["package_metadata"] = metadata

        wrapper = activate_installed_layout(
            shake_home=shake_home,
            bin_dir=bin_dir,
            release_tag=args.release_tag,
        )

        # Verify bundled helper binaries execute on this target.
        code_mode_record = run_command(
            "codex-code-mode-host --help",
            [str(install_dir / "bin" / "codex-code-mode-host"), "--help"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="helpers",
        )
        if "Usage:" not in (code_mode_record.stdout + code_mode_record.stderr):
            raise SmokeError(
                "helpers",
                f"unexpected codex-code-mode-host --help output: {code_mode_record.stdout!r}",
            )
        rg_record = run_command(
            "rg --version",
            [str(install_dir / "codex-path" / "rg"), "--version"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="helpers",
        )
        if "ripgrep" not in rg_record.stdout.lower():
            raise SmokeError(
                "helpers", f"unexpected rg --version output: {rg_record.stdout!r}"
            )

        # Verify installed wrapper CLI identity.
        short_version = run_command(
            "codex-shake -V",
            [str(wrapper), "-V"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="identity",
        )
        expected_short = f"codex-cli {args.version}"
        if short_version.stdout.strip() != expected_short:
            raise SmokeError(
                "identity",
                f"codex-shake -V reported {short_version.stdout.strip()!r}, expected {expected_short!r}",
            )
        long_version = run_command(
            "codex-shake --version",
            [str(wrapper), "--version"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="identity",
        )
        summary["cli_identity"] = verify_version_identity(
            "identity",
            "codex-shake --version",
            long_version.stdout,
            expected_version=args.version,
            expected_release_tag=args.release_tag,
            expected_source_sha=args.source_sha,
            expected_build_revision=args.build_revision,
        )

        # Confirm CODEX_HOME starts clean before daemon seeding.
        if (codex_home / "packages" / "app-server-daemon").exists() or (
            codex_home / "app-server-daemon"
        ).exists():
            raise SmokeError("daemon-start", "CODEX_HOME was not clean before start")

        daemon_touched = True
        start_record = run_command(
            "daemon start",
            [str(wrapper), "app-server", "daemon", "start"],
            env=env,
            cwd=home_dir,
            timeout=remaining(args.timeout_seconds),
            records=records,
            phase="daemon-start",
        )
        start_payload = parse_json_output(
            "daemon-start", "daemon start", start_record.stdout
        )
        started_pid = start_payload.get("pid")
        if (
            isinstance(started_pid, int)
            and not isinstance(started_pid, bool)
            and started_pid > 1
        ):
            tracked_pids.add(started_pid)
            summary["daemon_pid"] = started_pid

        if start_payload.get("status") != "started":
            raise SmokeError(
                "daemon-start",
                f"expected status='started', got {start_payload.get('status')!r}",
            )
        if start_payload.get("backend") != "pid":
            raise SmokeError(
                "daemon-start",
                f"expected backend='pid', got {start_payload.get('backend')!r}",
            )
        if not (
            isinstance(started_pid, int)
            and not isinstance(started_pid, bool)
            and started_pid > 1
        ):
            raise SmokeError(
                "daemon-start", f"expected positive daemon pid, got {started_pid!r}"
            )
        for field in ("cliVersion", "appServerVersion", "managedCodexVersion"):
            if start_payload.get(field) != args.version:
                raise SmokeError(
                    "daemon-start",
                    f"start output {field}={start_payload.get(field)!r}, expected {args.version!r}",
                )

        reported_socket = start_payload.get("socketPath")
        if not isinstance(reported_socket, str) or Path(reported_socket).resolve(
            strict=False
        ) != expected_socket.resolve(strict=False):
            raise SmokeError(
                "daemon-start",
                f"unexpected socketPath {reported_socket!r}, expected {str(expected_socket)!r}",
            )

        managed_codex_raw = start_payload.get("managedCodexPath")
        if not isinstance(managed_codex_raw, str) or not managed_codex_raw:
            raise SmokeError(
                "daemon-start",
                f"missing managedCodexPath in start output: {start_payload!r}",
            )
        managed_codex_path = Path(managed_codex_raw)
        summary["managed_codex_path"] = str(managed_codex_path)
        managed_root = (codex_home / "packages" / "app-server-daemon").resolve()
        managed_resolved = managed_codex_path.resolve(strict=False)
        if managed_root not in managed_resolved.parents:
            raise SmokeError(
                "daemon-seed",
                f"managedCodexPath {managed_codex_path} is outside {managed_root}",
            )
        if not _is_executable_file(managed_codex_path):
            raise SmokeError(
                "daemon-seed",
                f"seeded managed daemon binary is missing or not executable: {managed_codex_path}",
            )
        if not (managed_root / "current").is_symlink():
            raise SmokeError(
                "daemon-seed",
                f"expected seeded selection symlink at {managed_root / 'current'}",
            )

        # Verify pid file and live owned daemon process; confirm upstream updater
        # did not launch under fork policy.
        daemon_pid_file = codex_home / "app-server-daemon" / "daemon.pid"
        file_pid = read_pid_file(daemon_pid_file)
        if file_pid != started_pid:
            raise SmokeError(
                "daemon-ready",
                f"daemon.pid recorded {file_pid!r}, expected {started_pid!r}",
            )
        if not pid_is_alive(started_pid):
            raise SmokeError(
                "daemon-ready", f"daemon pid {started_pid} is not running after start"
            )
        updater_pid_file = codex_home / "app-server-daemon" / "daemon-updater.pid"
        if updater_pid_file.exists():
            updater_pid = read_pid_file(updater_pid_file)
            if updater_pid is not None:
                tracked_pids.add(updater_pid)
            raise SmokeError(
                "daemon-ready",
                f"unexpected daemon-updater.pid present under fork policy: {updater_pid_file}",
            )

        # Verify the seeded managed package binary carries the exact fork identity.
        managed_version = run_command(
            "managed codex --version",
            [str(managed_codex_path), "--version"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="daemon-seed",
        )
        summary["managed_identity"] = verify_version_identity(
            "daemon-seed",
            "managed codex --version",
            managed_version.stdout,
            expected_version=args.version,
            expected_release_tag=args.release_tag,
            expected_source_sha=args.source_sha,
            expected_build_revision=args.build_revision,
        )

        # Independently probe daemon readiness over its Unix control socket.
        ready_record = run_command(
            "daemon version",
            [str(wrapper), "app-server", "daemon", "version"],
            env=env,
            cwd=home_dir,
            timeout=remaining(),
            records=records,
            phase="daemon-ready",
        )
        ready_payload = parse_json_output(
            "daemon-ready", "daemon version", ready_record.stdout
        )
        if ready_payload.get("status") != "running":
            raise SmokeError(
                "daemon-ready",
                f"expected status='running', got {ready_payload.get('status')!r}",
            )
        if ready_payload.get("backend") != "pid":
            raise SmokeError(
                "daemon-ready",
                f"expected backend='pid', got {ready_payload.get('backend')!r}",
            )
        for field in ("cliVersion", "appServerVersion", "managedCodexVersion"):
            if ready_payload.get(field) != args.version:
                raise SmokeError(
                    "daemon-ready",
                    f"version output {field}={ready_payload.get(field)!r}, expected {args.version!r}",
                )
        ready_socket = ready_payload.get("socketPath")
        if not isinstance(ready_socket, str) or Path(ready_socket).resolve(
            strict=False
        ) != expected_socket.resolve(strict=False):
            raise SmokeError(
                "daemon-ready",
                f"version socketPath {ready_socket!r} does not match {str(expected_socket)!r}",
            )
        ready_managed = ready_payload.get("managedCodexPath")
        if (
            not isinstance(ready_managed, str)
            or Path(ready_managed).resolve(strict=False) != managed_resolved
        ):
            raise SmokeError(
                "daemon-ready",
                f"version managedCodexPath {ready_managed!r} does not match {str(managed_resolved)!r}",
            )

        # Cleanly stop the owned daemon and confirm it exited.
        stop_record = run_command(
            "daemon stop",
            [str(wrapper), "app-server", "daemon", "stop"],
            env=env,
            cwd=home_dir,
            timeout=args.stop_timeout_seconds,
            records=records,
            phase="daemon-stop",
        )
        stop_payload = parse_json_output(
            "daemon-stop", "daemon stop", stop_record.stdout
        )
        if stop_payload.get("status") != "stopped":
            raise SmokeError(
                "daemon-stop",
                f"expected status='stopped', got {stop_payload.get('status')!r}",
            )
        if not wait_for_pid_exit(started_pid, min(5.0, args.stop_timeout_seconds)):
            raise SmokeError(
                "daemon-stop",
                f"owned daemon pid {started_pid} was still running after daemon stop",
            )
        daemon_stopped_cleanly = True

        post_stop = run_command(
            "post-stop daemon version",
            [str(wrapper), "app-server", "daemon", "version"],
            env=env,
            cwd=home_dir,
            timeout=min(10.0, args.stop_timeout_seconds),
            records=records,
            phase="daemon-stop",
            allow_failure=True,
        )
        if post_stop.returncode == 0:
            raise SmokeError(
                "daemon-stop",
                f"daemon version still succeeded after stop: {post_stop.stdout!r}",
            )

        summary["status"] = "passed"
    except BaseException as error:
        summary["status"] = "failed"
        summary["error"] = str(error)
        raise
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)

        try:
            for pid_filename in ("daemon.pid", "daemon-updater.pid"):
                discovered = read_pid_file(
                    codex_home / "app-server-daemon" / pid_filename
                )
                if discovered is not None:
                    tracked_pids.add(discovered)

            if daemon_touched and not daemon_stopped_cleanly:
                if wrapper is not None and wrapper.is_file():
                    try:
                        stop_cleanup = run_command(
                            "cleanup daemon stop",
                            [str(wrapper), "app-server", "daemon", "stop"],
                            env=env,
                            cwd=home_dir,
                            timeout=args.stop_timeout_seconds,
                            records=records,
                            phase="cleanup",
                            allow_failure=True,
                        )
                        cleanup_actions.append(
                            f"cleanup daemon stop exited {stop_cleanup.returncode}"
                        )
                    except SmokeError as stop_error:
                        cleanup_actions.append(
                            f"cleanup daemon stop error: {stop_error}"
                        )
                for pid_filename in ("daemon.pid", "daemon-updater.pid"):
                    discovered = read_pid_file(
                        codex_home / "app-server-daemon" / pid_filename
                    )
                    if discovered is not None:
                        tracked_pids.add(discovered)

            for pid in sorted(tracked_pids):
                terminate_owned_pid(pid, temp_root, codex_home, cleanup_actions)

            summary["commands"] = [asdict(record) for record in records]

            if summary["status"] != "passed" and args.failure_log_dir is not None:
                try:
                    write_failure_diagnostics(
                        args.failure_log_dir,
                        summary=summary,
                        temp_root=temp_root,
                        codex_home=codex_home,
                    )
                except OSError as diag_error:
                    print(
                        f"fork-release-daemon-smoke: failed to write diagnostics: {diag_error}",
                        file=sys.stderr,
                    )
            if args.summary_json is not None:
                try:
                    args.summary_json.parent.mkdir(parents=True, exist_ok=True)
                    args.summary_json.write_text(
                        json.dumps(summary, indent=2) + "\n", encoding="utf-8"
                    )
                except OSError as summary_error:
                    print(
                        f"fork-release-daemon-smoke: failed to write summary JSON: {summary_error}",
                        file=sys.stderr,
                    )
        finally:
            shutil.rmtree(temp_root, ignore_errors=True)

    return summary


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--archive",
        type=Path,
        required=True,
        help="Path to built codex-<target>.tar.gz fork release archive.",
    )
    parser.add_argument(
        "--target",
        required=True,
        help="Expected Rust target triple (for example x86_64-unknown-linux-gnu).",
    )
    parser.add_argument(
        "--version",
        required=True,
        help="Expected Codex semver version (for example 0.179.0).",
    )
    parser.add_argument(
        "--release-tag",
        required=True,
        help="Expected fork release tag embedded in the binary.",
    )
    parser.add_argument(
        "--source-sha",
        required=True,
        help="Expected 40-character source commit SHA embedded in the binary.",
    )
    parser.add_argument(
        "--build-revision",
        default=None,
        help="Optional CLI build revision (for example 287.2) to verify in --version.",
    )
    parser.add_argument(
        "--timeout-seconds",
        type=float,
        default=DEFAULT_TIMEOUT_SECONDS,
        help="Overall bounded timeout budget for the smoke run in seconds.",
    )
    parser.add_argument(
        "--stop-timeout-seconds",
        type=float,
        default=DEFAULT_STOP_TIMEOUT_SECONDS,
        help="Bounded timeout for daemon stop and cleanup in seconds.",
    )
    parser.add_argument(
        "--failure-log-dir",
        type=Path,
        default=None,
        help="Directory to write bounded failure diagnostics when the smoke fails.",
    )
    parser.add_argument(
        "--summary-json",
        type=Path,
        default=None,
        help="Optional path to write the structured JSON smoke summary.",
    )
    parser.add_argument(
        "--temp-base",
        type=Path,
        default=None,
        help="Optional base directory for the isolated temp workspace.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        summary = run_smoke(args)
    except SmokeError as error:
        print(f"fork-release-daemon-smoke: {error}", file=sys.stderr)
        return 1
    except _SignalAbort as abort:
        print(f"fork-release-daemon-smoke: {abort}", file=sys.stderr)
        return 128 + abort.signum
    print(
        f"fork-release-daemon-smoke: passed for {args.target} "
        f"({args.release_tag}, pid={summary['daemon_pid']})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
