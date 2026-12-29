#!/usr/bin/env python3
"""Offline unit tests for .github/scripts/fork-release-daemon-smoke.py."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
from unittest import mock


SCRIPT_DIR = Path(__file__).resolve().parent
SMOKE_SCRIPT = SCRIPT_DIR / "fork-release-daemon-smoke.py"

VERSION = "0.179.0"
SOURCE_SHA = "1111111111111111111111111111111111111111"
BUILD_REVISION = "287.2"
RELEASE_TAG = (
    "local-features-v0.179.0-main-r20261218191123."
    "0000000000002996de34f6b6ecea000000000000011f00000002"
)


def load_smoke_module():
    spec = importlib.util.spec_from_file_location(
        "fork_release_daemon_smoke", SMOKE_SCRIPT
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


SMOKE_MOD = load_smoke_module()


def make_mock_codex_script(
    *,
    version: str = VERSION,
    source_sha: str = SOURCE_SHA,
    release_tag: str = RELEASE_TAG,
    build_revision: str = BUILD_REVISION,
    mode: str = "healthy",
    pid_record_file: Path | None = None,
    env_dump_file: Path | None = None,
) -> str:
    pid_record_str = str(pid_record_file) if pid_record_file is not None else ""
    env_dump_str = str(env_dump_file) if env_dump_file is not None else ""
    return textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json
        import os
        from pathlib import Path
        import shutil
        import signal
        import subprocess
        import sys
        import time

        VERSION = {version!r}
        SOURCE_SHA = {source_sha!r}
        RELEASE_TAG = {release_tag!r}
        BUILD_REVISION = {build_revision!r}
        MODE = {mode!r}
        PID_RECORD_FILE = {pid_record_str!r}
        ENV_DUMP_FILE = {env_dump_str!r}

        def record_pid(pid: int) -> None:
            if PID_RECORD_FILE:
                with open(PID_RECORD_FILE, "a", encoding="utf-8") as fh:
                    fh.write(f"{{pid}}\\n")

        def dump_env() -> None:
            if ENV_DUMP_FILE:
                Path(ENV_DUMP_FILE).write_text(
                    json.dumps(dict(os.environ), indent=2), encoding="utf-8"
                )

        def pid_alive(pid: int) -> bool:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return False
            except PermissionError:
                return True
            proc_stat = Path(f"/proc/{{pid}}/stat")
            if proc_stat.is_file():
                try:
                    text = proc_stat.read_text(encoding="utf-8", errors="replace")
                    rparen = text.rfind(")")
                    if rparen != -1 and text[rparen + 2 :].split()[0] == "Z":
                        return False
                except OSError:
                    pass
            return True

        args = sys.argv[1:]
        if args == ["-V"]:
            print(f"codex-cli {{VERSION}}")
            sys.exit(0)
        if args == ["--version"]:
            print(f"codex-cli {{VERSION}}")
            print("Shake feature version: 0.4.0")
            print(f"CLI build: {{BUILD_REVISION}}")
            print(f"Source commit: {{SOURCE_SHA}}")
            print(f"Release tag: {{RELEASE_TAG}}")
            sys.exit(0)
        if args[:2] == ["mock-worker", "--stay-alive"]:
            if MODE == "ignore_sigterm":
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            while True:
                time.sleep(1)

        if args[:2] != ["app-server", "daemon"] or len(args) < 3:
            sys.stderr.write(f"unexpected args: {{args!r}}\\n")
            sys.exit(2)

        subcmd = args[2]
        codex_home = Path(os.environ["CODEX_HOME"])
        state_dir = codex_home / "app-server-daemon"
        control_dir = codex_home / "app-server-control"
        socket_path = control_dir / "app-server-control.sock"
        pid_file = state_dir / "daemon.pid"
        stderr_log = state_dir / "daemon.stderr.log"
        pkg_root = codex_home / "packages" / "app-server-daemon"
        current_bin = pkg_root / "current" / "bin" / "codex"

        if subcmd == "start":
            dump_env()
            state_dir.mkdir(parents=True, exist_ok=True)
            control_dir.mkdir(parents=True, exist_ok=True)
            stderr_log.write_text("mock daemon stderr startup log\\n", encoding="utf-8")

            # Verify canonical package layout discovery via canonicalized executable.
            exe = Path(__file__).resolve()
            if exe.parent.name != "bin" or not (exe.parent.parent / "codex-package.json").is_file():
                sys.stderr.write("this CLI has no complete local package\\n")
                sys.exit(1)

            if MODE == "start_fail":
                stderr_log.write_text("fatal: simulated startup failure\\n", encoding="utf-8")
                sys.stderr.write("simulated daemon start error\\n")
                sys.exit(1)

            source_pkg = exe.parent.parent
            metadata = json.loads((source_pkg / "codex-package.json").read_text(encoding="utf-8"))
            release_dir = pkg_root / "releases" / f"{{metadata['version']}}-{{metadata['target']}}"
            if not release_dir.exists():
                shutil.copytree(source_pkg, release_dir, symlinks=True)
            current_link = pkg_root / "current"
            if current_link.exists() or current_link.is_symlink():
                current_link.unlink()
            current_link.symlink_to(release_dir)

            worker = subprocess.Popen(
                [str(current_bin), "mock-worker", "--stay-alive", str(codex_home)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            record_pid(worker.pid)
            pid_file.write_text(
                json.dumps({{"pid": worker.pid, "processStartTime": "0"}}) + "\\n",
                encoding="utf-8",
            )
            socket_path.write_text("mock-socket\\n", encoding="utf-8")

            if MODE == "spawn_updater":
                updater = subprocess.Popen(
                    [str(current_bin), "mock-worker", "--stay-alive", str(codex_home), "updater"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
                record_pid(updater.pid)
                (state_dir / "daemon-updater.pid").write_text(
                    json.dumps({{"pid": updater.pid, "processStartTime": "0"}}) + "\\n",
                    encoding="utf-8",
                )

            if MODE == "start_timeout":
                time.sleep(30)

            output = {{
                "status": "started",
                "backend": "pid",
                "pid": worker.pid,
                "managedCodexPath": str(current_bin),
                "managedCodexVersion": VERSION,
                "socketPath": str(socket_path),
                "cliVersion": VERSION,
                "appServerVersion": VERSION,
            }}
            print(json.dumps(output))
            sys.exit(0)

        if subcmd == "version":
            if MODE in ("unhealthy_version", "unhealthy_and_stop_fails", "ignore_sigterm"):
                sys.stderr.write("simulated control socket probe failure\\n")
                sys.exit(1)
            if not pid_file.is_file() or not socket_path.is_file():
                sys.stderr.write("daemon is not running\\n")
                sys.exit(1)
            data = json.loads(pid_file.read_text(encoding="utf-8"))
            if not pid_alive(data["pid"]):
                sys.stderr.write("daemon pid is not alive\\n")
                sys.exit(1)
            output = {{
                "status": "running",
                "backend": "pid",
                "managedCodexPath": str(current_bin),
                "managedCodexVersion": VERSION,
                "socketPath": str(socket_path),
                "cliVersion": VERSION,
                "appServerVersion": VERSION,
            }}
            print(json.dumps(output))
            sys.exit(0)

        if subcmd == "stop":
            if MODE in ("unhealthy_and_stop_fails", "ignore_sigterm"):
                sys.stderr.write("simulated stop failure\\n")
                sys.exit(1)
            if pid_file.is_file():
                data = json.loads(pid_file.read_text(encoding="utf-8"))
                pid = data["pid"]
                try:
                    os.kill(pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                for _ in range(50):
                    if not pid_alive(pid):
                        break
                    time.sleep(0.05)
                pid_file.unlink(missing_ok=True)
            socket_path.unlink(missing_ok=True)
            output = {{
                "status": "stopped",
                "backend": "pid",
                "managedCodexPath": str(current_bin),
                "managedCodexVersion": VERSION,
                "socketPath": str(socket_path),
                "cliVersion": VERSION,
                "appServerVersion": None,
            }}
            print(json.dumps(output))
            sys.exit(0)

        sys.stderr.write(f"unknown daemon subcommand: {{subcmd}}\\n")
        sys.exit(2)
        """
    )


def build_mock_archive(
    dest_archive: Path,
    *,
    target: str = "x86_64-unknown-linux-gnu",
    version: str = VERSION,
    source_sha: str = SOURCE_SHA,
    release_tag: str = RELEASE_TAG,
    build_revision: str = BUILD_REVISION,
    mode: str = "healthy",
    include_bwrap: bool | None = None,
    include_root_symlinks: bool = True,
    metadata_overrides: dict | None = None,
    pid_record_file: Path | None = None,
    env_dump_file: Path | None = None,
) -> Path:
    if include_bwrap is None:
        include_bwrap = "linux" in target

    with tempfile.TemporaryDirectory() as stage_tmp:
        stage = Path(stage_tmp)
        for rel in ("bin", "codex-path", "codex-resources"):
            (stage / rel).mkdir(parents=True, exist_ok=True)

        codex_bin = stage / "bin" / "codex"
        codex_bin.write_text(
            make_mock_codex_script(
                version=version,
                source_sha=source_sha,
                release_tag=release_tag,
                build_revision=build_revision,
                mode=mode,
                pid_record_file=pid_record_file,
                env_dump_file=env_dump_file,
            ),
            encoding="utf-8",
        )
        codex_bin.chmod(0o755)

        for helper_name, helper_body in (
            (
                "bin/codex-code-mode-host",
                "#!/bin/sh\necho 'Usage: codex-code-mode-host'\n",
            ),
            ("bin/codex-exec-server", "#!/bin/sh\necho 'codex-exec-server'\n"),
            ("codex-path/rg", "#!/bin/sh\necho 'ripgrep 14.1.0'\n"),
        ):
            path = stage / helper_name
            path.write_text(helper_body, encoding="utf-8")
            path.chmod(0o755)

        (stage / "codex-resources" / "NOTICE").write_text("NOTICE\n", encoding="utf-8")
        if include_bwrap:
            bwrap = stage / "codex-resources" / "bwrap"
            bwrap.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            bwrap.chmod(0o755)

        metadata = {
            "layoutVersion": 1,
            "version": version,
            "target": target,
            "variant": "codex",
            "entrypoint": "bin/codex",
            "execServer": "bin/codex-exec-server",
            "resourcesDir": "codex-resources",
            "pathDir": "codex-path",
        }
        if metadata_overrides:
            metadata.update(metadata_overrides)
        (stage / "codex-package.json").write_text(
            json.dumps(metadata, indent=2) + "\n", encoding="utf-8"
        )

        if include_root_symlinks:
            os.symlink("bin/codex", stage / "codex")
            os.symlink("bin/codex-code-mode-host", stage / "codex-code-mode-host")

        with tarfile.open(dest_archive, "w:gz") as archive:
            for entry in sorted(stage.iterdir()):
                archive.add(entry, arcname=entry.name)

    return dest_archive


class ForkReleaseDaemonSmokeTest(unittest.TestCase):
    def _run_smoke(
        self,
        archive: Path,
        *,
        target: str = "x86_64-unknown-linux-gnu",
        version: str = VERSION,
        release_tag: str = RELEASE_TAG,
        source_sha: str = SOURCE_SHA,
        build_revision: str | None = BUILD_REVISION,
        timeout_seconds: float = 15.0,
        stop_timeout_seconds: float = 5.0,
        failure_log_dir: Path | None = None,
        summary_json: Path | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [
            sys.executable,
            str(SMOKE_SCRIPT),
            "--archive",
            str(archive),
            "--target",
            target,
            "--version",
            version,
            "--release-tag",
            release_tag,
            "--source-sha",
            source_sha,
            "--timeout-seconds",
            str(timeout_seconds),
            "--stop-timeout-seconds",
            str(stop_timeout_seconds),
        ]
        if build_revision is not None:
            cmd.extend(["--build-revision", build_revision])
        if failure_log_dir is not None:
            cmd.extend(["--failure-log-dir", str(failure_log_dir)])
        if summary_json is not None:
            cmd.extend(["--summary-json", str(summary_json)])
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            timeout=30,
            check=False,
        )

    def test_happy_path_linux_and_macos_layouts(self) -> None:
        for target in ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin"):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                pid_log = root / "pids.txt"
                env_dump = root / "env.json"
                summary_path = root / "summary.json"
                archive = build_mock_archive(
                    root / f"codex-{target}.tar.gz",
                    target=target,
                    pid_record_file=pid_log,
                    env_dump_file=env_dump,
                )

                result = self._run_smoke(
                    archive,
                    target=target,
                    summary_json=summary_path,
                    extra_env={
                        "OPENAI_API_KEY": "should-be-scrubbed",
                        "CODEX_API_KEY": "should-be-scrubbed",
                        "CODEX_HOME": "/should/not/be/used",
                    },
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("fork-release-daemon-smoke: passed", result.stdout)

                summary = json.loads(summary_path.read_text(encoding="utf-8"))
                self.assertEqual(summary["status"], "passed")
                self.assertIn(f"Release tag: {RELEASE_TAG}", summary["cli_identity"])
                self.assertIn(
                    f"Release tag: {RELEASE_TAG}", summary["managed_identity"]
                )
                self.assertFalse(Path(summary["temp_root"]).exists())

                pids = [
                    int(line)
                    for line in pid_log.read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                self.assertEqual(pids, [summary["daemon_pid"]])
                self.assertFalse(SMOKE_MOD.pid_is_alive(pids[0]))

                seen_env = json.loads(env_dump.read_text(encoding="utf-8"))
                self.assertNotIn("OPENAI_API_KEY", seen_env)
                self.assertNotIn("CODEX_API_KEY", seen_env)
                self.assertEqual(seen_env["CODEX_HOME"], summary["codex_home"])

    def test_start_failure_records_diagnostics_and_cleans_workspace(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            diag_dir = root / "diagnostics"
            archive = build_mock_archive(
                root / "codex.tar.gz",
                mode="start_fail",
            )
            result = self._run_smoke(archive, failure_log_dir=diag_dir)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("[daemon-start]", result.stderr)

            summary = json.loads(
                (diag_dir / "summary.json").read_text(encoding="utf-8")
            )
            self.assertEqual(summary["status"], "failed")
            self.assertFalse(Path(summary["temp_root"]).exists())
            self.assertIn(
                "simulated startup failure",
                (diag_dir / "daemon.stderr.log").read_text(encoding="utf-8"),
            )
            self.assertTrue((diag_dir / "workspace-tree.txt").is_file())

    def test_unhealthy_version_probe_stops_daemon_and_leaves_no_orphan(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pid_log = root / "pids.txt"
            diag_dir = root / "diagnostics"
            archive = build_mock_archive(
                root / "codex.tar.gz",
                mode="unhealthy_version",
                pid_record_file=pid_log,
            )
            result = self._run_smoke(archive, failure_log_dir=diag_dir)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("[daemon-ready]", result.stderr)

            pids = [
                int(line)
                for line in pid_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(pids), 1)
            self.assertTrue(SMOKE_MOD.wait_for_pid_exit(pids[0], 2.0))

            summary = json.loads(
                (diag_dir / "summary.json").read_text(encoding="utf-8")
            )
            self.assertEqual(summary["status"], "failed")
            self.assertFalse(Path(summary["temp_root"]).exists())

    def test_stubborn_orphan_is_terminated_when_stop_fails(self) -> None:
        for mode in ("unhealthy_and_stop_fails", "ignore_sigterm"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                pid_log = root / "pids.txt"
                diag_dir = root / "diagnostics"
                archive = build_mock_archive(
                    root / "codex.tar.gz",
                    mode=mode,
                    pid_record_file=pid_log,
                )
                result = self._run_smoke(
                    archive,
                    failure_log_dir=diag_dir,
                    stop_timeout_seconds=3.0,
                )
                self.assertNotEqual(result.returncode, 0)
                pids = [
                    int(line)
                    for line in pid_log.read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                self.assertEqual(len(pids), 1)
                self.assertFalse(SMOKE_MOD.pid_is_alive(pids[0]))

                summary = json.loads(
                    (diag_dir / "summary.json").read_text(encoding="utf-8")
                )
                self.assertTrue(
                    any("SIGTERM" in action for action in summary["cleanup_actions"]),
                    summary["cleanup_actions"],
                )
                if mode == "ignore_sigterm":
                    self.assertTrue(
                        any(
                            "SIGKILL" in action for action in summary["cleanup_actions"]
                        ),
                        summary["cleanup_actions"],
                    )
                self.assertFalse(Path(summary["temp_root"]).exists())

    def test_start_timeout_cleans_up_spawned_daemon(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pid_log = root / "pids.txt"
            diag_dir = root / "diagnostics"
            archive = build_mock_archive(
                root / "codex.tar.gz",
                mode="start_timeout",
                pid_record_file=pid_log,
            )
            result = self._run_smoke(
                archive,
                timeout_seconds=2.0,
                stop_timeout_seconds=4.0,
                failure_log_dir=diag_dir,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("timed out", result.stderr)

            pids = [
                int(line)
                for line in pid_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(pids), 1)
            self.assertFalse(SMOKE_MOD.pid_is_alive(pids[0]))

    def test_unexpected_updater_pid_fails_and_is_cleaned_up(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pid_log = root / "pids.txt"
            archive = build_mock_archive(
                root / "codex.tar.gz",
                mode="spawn_updater",
                pid_record_file=pid_log,
            )
            result = self._run_smoke(archive)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("daemon-updater.pid", result.stderr)
            pids = [
                int(line)
                for line in pid_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(pids), 2)
            for pid in pids:
                self.assertFalse(SMOKE_MOD.pid_is_alive(pid))

    def test_layout_and_identity_rejections(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            no_bwrap = build_mock_archive(
                root / "no-bwrap.tar.gz",
                target="x86_64-unknown-linux-gnu",
                include_bwrap=False,
            )
            result = self._run_smoke(no_bwrap, target="x86_64-unknown-linux-gnu")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("codex-resources/bwrap", result.stderr)

            no_symlinks = build_mock_archive(
                root / "no-symlinks.tar.gz",
                include_root_symlinks=False,
            )
            result = self._run_smoke(no_symlinks)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("root symlink", result.stderr)

            bad_meta = build_mock_archive(
                root / "bad-meta.tar.gz",
                metadata_overrides={"target": "aarch64-apple-darwin"},
            )
            result = self._run_smoke(bad_meta, target="x86_64-unknown-linux-gnu")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("codex-package.json field 'target'", result.stderr)

            wrong_tag = build_mock_archive(
                root / "wrong-tag.tar.gz",
                release_tag="local-features-v0.179.0-main-r20261218191123.wrong",
            )
            result = self._run_smoke(wrong_tag)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Release tag:", result.stderr)

    def test_rejects_escaping_symlink_in_archive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive_path = root / "evil.tar.gz"
            with tarfile.open(archive_path, "w:gz") as archive:
                info = tarfile.TarInfo(name="codex")
                info.type = tarfile.SYMTYPE
                info.linkname = "../../etc/passwd"
                archive.addfile(info)
            result = self._run_smoke(archive_path)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("escapes root", result.stderr)

    def test_terminate_owned_pid_refuses_unrelated_process(self) -> None:
        # Spawn a benign unrelated sleep process whose cmdline/env do not match
        # a fake workspace, and verify terminate_owned_pid refuses to signal it.
        proc = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            with tempfile.TemporaryDirectory() as fake_ws:
                ws = Path(fake_ws)
                actions: list[str] = []
                SMOKE_MOD.terminate_owned_pid(proc.pid, ws, ws / "c", actions)
                self.assertTrue(SMOKE_MOD.pid_is_alive(proc.pid))
                self.assertTrue(
                    any(action.startswith("skip pid ") for action in actions), actions
                )
        finally:
            proc.terminate()
            proc.wait(timeout=5)

    def test_ps_fallback_paths_without_proc(self) -> None:
        with tempfile.TemporaryDirectory() as fake_ws:
            ws = Path(fake_ws).resolve()
            codex_home = ws / "c"
            seen_cmds: list[list[str]] = []

            def fake_run(cmd, **_kwargs):
                seen_cmds.append(list(cmd))
                if "command=" in cmd:
                    return subprocess.CompletedProcess(
                        cmd,
                        0,
                        stdout=f"{codex_home}/packages/app-server-daemon/current/bin/codex\n",
                    )
                if "state=" in cmd:
                    return subprocess.CompletedProcess(cmd, 0, stdout="Z+\n")
                raise AssertionError(f"unexpected command: {cmd!r}")

            with (
                mock.patch.object(Path, "is_dir", return_value=False),
                mock.patch.object(Path, "is_file", return_value=False),
                mock.patch.object(SMOKE_MOD.os, "kill", return_value=None),
                mock.patch.object(SMOKE_MOD.subprocess, "run", side_effect=fake_run),
            ):
                self.assertTrue(
                    SMOKE_MOD.pid_belongs_to_workspace(4242, ws, codex_home)
                )
                self.assertFalse(SMOKE_MOD.pid_is_alive(4242))

            self.assertIn(["ps", "-ww", "-p", "4242", "-o", "command="], seen_cmds)
            self.assertIn(["ps", "-p", "4242", "-o", "state="], seen_cmds)


if __name__ == "__main__":
    unittest.main()
