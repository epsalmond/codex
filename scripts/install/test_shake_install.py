#!/usr/bin/env python3

import fcntl
import hashlib
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import textwrap
import time
import unittest


INSTALL_SCRIPT = Path(__file__).parents[2] / "install.sh"
LOCAL_INSTALL_SCRIPT = Path(__file__).parents[2] / "scripts" / "shake-local-install.sh"
MAC_FALLBACK_SCRIPT = LOCAL_INSTALL_SCRIPT.with_name("fork-release-mac-fallback.sh")
IDENTITY_HELPER = (
    Path(__file__).parents[2] / ".github" / "scripts" / "fork-build-identity.py"
)
TAG = "local-features-v0.154.0-r202609131200.abcdef1"
ASSET = "codex-aarch64-apple-darwin.tar.gz"
PREVIOUS_SOURCE = "9eaf6d018de977d1e67475204e900ca79564a5d3"
TARGET_SOURCE = "4f39ba3e322901fd202eeb85bd5fdad85cd0d994"
SOURCE_RANGE = f"{PREVIOUS_SOURCE}...{TARGET_SOURCE}"


class ShakeInstallTest(unittest.TestCase):
    def test_default_paths_install_both_wrappers(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, bin_dir, _ = run_installer(root)

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((bin_dir / "codex-shake").is_file())
            self.assertTrue((bin_dir / "codex-shake-update").is_file())
            self.assertFalse((bin_dir / "codex-shake-estimate").exists())
            self.assertEqual(os.readlink(home_dir / "current"), TAG)

    def test_latest_selection_uses_maximum_release_identity(self) -> None:
        release_feed = json.dumps(
            [
                {
                    "tag_name": "local-features-v0.154.0-main-r202609140000.aaaaaaaaaaaa",
                    "draft": False,
                },
                {
                    "tag_name": "local-features-v0.154.0-main-r20260914000000.0000000000000001ffffffffffff",
                    "draft": False,
                },
                {
                    "tag_name": "local-features-v0.154.0-main-r20260914000000.0000000000000002aaaaaaaaaaaa",
                    "draft": False,
                },
                {
                    "tag_name": "local-features-v0.154.0-main-r20260914000000.0000000000000002.aaaaaaaaaaaa",
                    "draft": False,
                },
                {
                    "tag_name": "local-features-v9.9.9-r99999999999999.cccccccccccc",
                    "draft": True,
                },
                {
                    "tag_name": "local-features-vnot-a-release-r1.deadbeef",
                    "draft": False,
                },
            ]
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, _, _ = run_installer(
                root,
                tag=None,
                release_feed=release_feed,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                os.readlink(home_dir / "current"),
                "local-features-v0.154.0-main-r20260914000000.0000000000000002aaaaaaaaaaaa",
            )

    def test_latest_selection_treats_source_sequence_hex_as_numeric(self) -> None:
        release_feed = json.dumps(
            [
                {
                    "tag_name": "local-features-v0.154.0-main-r20260914000000.000000000000000Baaaaaaaaaaaa",
                    "draft": False,
                },
                {
                    "tag_name": "local-features-v0.154.0-main-r20260914000000.000000000000000abbbbbbbbbbbb",
                    "draft": False,
                },
            ]
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, _, _ = run_installer(
                root,
                tag=None,
                release_feed=release_feed,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                os.readlink(home_dir / "current"),
                "local-features-v0.154.0-main-r20260914000000.000000000000000Baaaaaaaaaaaa",
            )

    def test_latest_selection_accepts_fourteen_digits_and_ignores_fifteen(self) -> None:
        accepted = "local-features-v0.154.0-main-r20260914000000.abcdef123456"
        rejected = "local-features-v0.154.0-main-r202609140000000.ffffffffffff"
        release_feed = json.dumps(
            [
                {"tag_name": rejected, "draft": False},
                {"tag_name": accepted, "draft": False},
            ]
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, _, _ = run_installer(
                root,
                tag=None,
                release_feed=release_feed,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(os.readlink(home_dir / "current"), accepted)

    def test_latest_selection_orders_build_runs_and_attempts(self) -> None:
        prefix = "local-features-v0.154.0-main-r20260914000000."
        legacy = prefix + "0000000000000002" + "a" * 12
        run_one = legacy + "0000000000000001" + "00000001"
        run_two = legacy + "0000000000000002" + "00000001"
        attempt_two = legacy + "0000000000000002" + "00000002"
        later_source = (
            prefix + "0000000000000003" + "b" * 12 + "0000000000000001" + "00000001"
        )
        for tags, expected in [
            ([legacy, run_one], run_one),
            ([run_two, run_one], run_two),
            ([run_two, attempt_two], attempt_two),
            ([attempt_two, later_source], later_source),
        ]:
            with self.subTest(tags=tags), tempfile.TemporaryDirectory() as temp_dir:
                result, home_dir, _, _ = run_installer(
                    Path(temp_dir),
                    tag=None,
                    release_feed=json.dumps(
                        [{"tag_name": tag, "draft": False} for tag in tags]
                    ),
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(os.readlink(home_dir / "current"), expected)

    def test_new_install_explains_missing_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            result, _, _, _ = run_installer(Path(temp_dir))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("previous release baseline unavailable", result.stderr)
            self.assertIn(
                f"https://github.com/owner/repo/releases/tag/{TAG}", result.stderr
            )

    def test_already_current_does_not_fetch_changes(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, _, _ = run_installer(root, previous_tag=TAG)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"already current: {TAG}", result.stderr)
            self.assertNotIn("/compare/", (root / "requests.log").read_text())

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_update_range_includes_skipped_builds_and_treats_titles_as_data(
        self,
    ) -> None:
        previous = "local-features-v0.154.0-r202609101200.abcdef1"
        message = "Fix updater $(touch never-execute) `touch never-execute`\x1b[31m\nDetailed body"
        comparison = {
            "status": "ahead",
            "total_commits": 3,
            "commits": [
                {"commit": {"message": "Fix from skipped build"}},
                {"commit": {"message": "Upstream: improve tools"}},
                {"commit": {"message": message}},
            ],
        }
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, _, _ = run_installer(
                root, previous_tag=previous, comparison=comparison
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(os.readlink(home_dir / "current"), TAG)
            self.assertIn("including skipped builds", result.stderr)
            self.assertIn("Fix from skipped build", result.stderr)
            self.assertIn("Upstream: improve tools", result.stderr)
            self.assertIn("$(touch never-execute) `touch never-execute`", result.stderr)
            self.assertNotIn("\x1b", result.stderr)
            self.assertNotIn("Detailed body", result.stderr)
            self.assertFalse((root / "never-execute").exists())
            requests = (root / "requests.log").read_text().splitlines()
            self.assertEqual(
                [url for url in requests if "/compare/" in url],
                [
                    f"https://api.github.com/repos/owner/repo/compare/{SOURCE_RANGE}?per_page=100"
                ],
            )

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_notes_outage_and_malformed_response_do_not_fail_install(self) -> None:
        for failure in (True, False):
            with (
                self.subTest(outage=failure),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                result, home_dir, _, _ = run_installer(
                    Path(temp_dir),
                    previous_tag="old-build",
                    comparison_failure=failure,
                    comparison={"message": "not a comparison"},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(os.readlink(home_dir / "current"), TAG)
                self.assertIn(
                    "comparison unavailable; installation succeeded",
                    result.stderr,
                )
                self.assertIn(f"/releases/tag/{TAG}", result.stderr)
                self.assertNotIn("/compare/", result.stderr)
                self.assertNotIn("curl:", result.stderr)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_large_range_fetches_final_page_and_shows_newest_fork_fix(self) -> None:
        for total in (100, 101, 350):
            with self.subTest(total=total), tempfile.TemporaryDirectory() as temp_dir:
                comparison = {
                    "status": "ahead",
                    "total_commits": total,
                    "commits": [
                        {"commit": {"message": f"Old upstream change {i}"}}
                        for i in range(1, 100)
                    ]
                    + [{"commit": {"message": "Fresh fork fix"}}],
                }
                page = (total + 99) // 100
                final_commits = total - 100 * (page - 1)
                last_page = {
                    "status": "ahead",
                    "total_commits": total,
                    "commits": [
                        {"commit": {"message": f"Recent change {i}"}}
                        for i in range(final_commits - 1)
                    ]
                    + [{"commit": {"message": "Fresh fork fix"}}],
                }
                root = Path(temp_dir)
                result, _, _, _ = run_installer(
                    root,
                    previous_tag="old-build",
                    comparison=comparison,
                    comparison_last_page=last_page,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("  - Fresh fork fix\n", result.stderr)
                self.assertNotIn("  - Old upstream change 1\n", result.stderr)
                shown = min(12, final_commits)
                self.assertIn(
                    f"Showing {shown} of {total} commits (newest first)", result.stderr
                )
                requests = [
                    url
                    for url in (root / "requests.log").read_text().splitlines()
                    if "/compare/" in url
                ]
                self.assertEqual(len(requests), 2 if total > 100 else 1)
                if total > 100:
                    self.assertTrue(requests[-1].endswith(f"&page={page}"))
                    self.assertNotIn("Old upstream change", result.stderr)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_failed_or_malformed_final_page_does_not_show_old_titles(self) -> None:
        for failure in (True, False):
            with (
                self.subTest(outage=failure),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                result, home_dir, _, _ = run_installer(
                    Path(temp_dir),
                    previous_tag="old-build",
                    comparison={
                        "status": "ahead",
                        "total_commits": 350,
                        "commits": [{"commit": {"message": "Old title"}}],
                    },
                    comparison_last_page={
                        "status": "ahead",
                        "total_commits": 350,
                        "commits": [],
                    },
                    comparison_last_page_failure=failure,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(os.readlink(home_dir / "current"), TAG)
                self.assertIn(
                    "summary unavailable; installation succeeded", result.stderr
                )
                self.assertIn(f"/compare/{SOURCE_RANGE}", result.stderr)
                self.assertNotIn("Old title", result.stderr)
                self.assertNotIn("newest first", result.stderr)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_same_source_rebuild_and_rollback_are_explicit(self) -> None:
        for status, expected in [
            ("identical", "No source changes (rebuild of the same source)."),
            ("behind", "Source histories are behind;"),
        ]:
            with self.subTest(status=status), tempfile.TemporaryDirectory() as temp_dir:
                result, _, _, _ = run_installer(
                    Path(temp_dir),
                    previous_tag="old-build",
                    comparison={"status": status, "total_commits": 0, "commits": []},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(expected, result.stderr)

    def test_without_jq_selects_release_and_links_entire_update_range(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, home_dir, _, _ = run_installer(
                root,
                tag=None,
                without_jq=True,
                previous_tag="old-build",
                release_feed=json.dumps([{"tag_name": TAG, "draft": False}]),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(os.readlink(home_dir / "current"), TAG)
            self.assertIn("changelog summary unavailable without jq", result.stderr)
            self.assertIn(f"/compare/{SOURCE_RANGE}", result.stderr)
            self.assertIn(
                f"/compare/{SOURCE_RANGE}?per_page=100",
                (root / "requests.log").read_text(),
            )
            self.assertNotIn('"commits"', result.stdout + result.stderr)

    def test_inaccessible_source_comparison_never_emits_broken_link(self) -> None:
        for without_jq in (False, True):
            with (
                self.subTest(without_jq=without_jq),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                root = Path(temp_dir)
                result, home_dir, _, _ = run_installer(
                    root,
                    previous_tag="unpushed-local-build",
                    without_jq=without_jq,
                    comparison_failure=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(os.readlink(home_dir / "current"), TAG)
                self.assertIn("comparison unavailable", result.stderr)
                self.assertIn(f"/releases/tag/{TAG}", result.stderr)
                self.assertNotIn("/compare/", result.stderr)
                self.assertNotIn("curl:", result.stderr)
                self.assertIn(
                    f"/compare/{SOURCE_RANGE}?per_page=100",
                    (root / "requests.log").read_text(),
                )

    @unittest.skipUnless(shutil.which("jq"), "jq needed for structured summary checks")
    def test_unpublished_local_build_compares_embedded_full_source_commits(
        self,
    ) -> None:
        previous = (
            "local-features-v0.163.0-main-r202610222029."
            "00000000000029529eaf6d018de9000000000000000100000000"
        )
        target = (
            "local-features-v0.163.0-main-r20261025061926."
            "00000000000029514f39ba3e322900000000000000c900000001"
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, _, _ = run_installer(
                root,
                previous_tag=previous,
                tag=target,
                previous_version=(
                    f"codex-cli 0.163.0\nShake feature version: 0.4.0\nCLI build: local 1\n"
                    f"Source commit: {PREVIOUS_SOURCE}\nRelease tag: {previous}\n"
                ),
                target_version=(
                    f"codex-cli 0.163.0\nShake feature version: 0.4.0\nCLI build: 201.1\n"
                    f"Source commit: {TARGET_SOURCE}\nRelease tag: {target}\n"
                ),
                comparison={
                    "status": "ahead",
                    "total_commits": 1,
                    "commits": [
                        {"commit": {"message": "Recovered local build history"}}
                    ],
                },
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Recovered local build history", result.stderr)
            self.assertIn(f"/compare/{SOURCE_RANGE}", result.stderr)
            requests = (root / "requests.log").read_text().splitlines()
            self.assertEqual(
                [url for url in requests if "api.github.com" in url],
                [
                    f"https://api.github.com/repos/owner/repo/compare/{SOURCE_RANGE}?per_page=100"
                ],
            )
            self.assertNotIn(f"/compare/{previous}", result.stderr)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for legacy identity lookup")
    def test_legacy_binaries_resolve_published_tags_to_full_commits(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, _, _ = run_installer(
                root,
                previous_tag="legacy-build",
                previous_version="codex-cli 0.154.0",
                target_version="codex-cli 0.154.0",
                commit_sources={
                    "legacy-build": {"sha": PREVIOUS_SOURCE},
                    TAG: {"sha": TARGET_SOURCE},
                },
                comparison={"status": "identical", "total_commits": 0, "commits": []},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("No source changes", result.stderr)
            self.assertIn(f"/compare/{SOURCE_RANGE}", result.stderr)
            requests = (root / "requests.log").read_text()
            self.assertIn("/commits/legacy-build", requests)
            self.assertIn(f"/commits/{TAG}", requests)
            self.assertIn(f"/compare/{SOURCE_RANGE}?per_page=100", requests)
            self.assertEqual(requests.count("api.github.com"), 3)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for legacy identity lookup")
    def test_invalid_or_missing_baseline_is_honest_and_never_invents_compare_link(
        self,
    ) -> None:
        for metadata in (
            "",
            "Source commit: unknown (legacy build)",
            "Source commit: 9eaf6d018de9",
            "Source commit: " + "z" * 40,
            "Source commit: " + "a" * 64,
            f"Source commit: {PREVIOUS_SOURCE}\nSource commit: {PREVIOUS_SOURCE}",
            "Source commit: $(touch never-execute)",
        ):
            with (
                self.subTest(metadata=metadata),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                root = Path(temp_dir)
                result, home_dir, _, _ = run_installer(
                    root, previous_tag="unpublished-build", previous_version=metadata
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(os.readlink(home_dir / "current"), TAG)
                self.assertIn("previous source baseline unavailable", result.stderr)
                self.assertIn(f"/releases/tag/{TAG}", result.stderr)
                self.assertNotIn("/compare/", result.stderr)
                self.assertNotIn("/compare/", (root / "requests.log").read_text())
                self.assertNotIn("curl:", result.stderr)
                self.assertFalse((root / "never-execute").exists())

    @unittest.skipUnless(shutil.which("jq"), "jq needed for legacy identity lookup")
    def test_invalid_remote_identity_never_emits_compare_link(self) -> None:
        for identity in (
            {},
            {"sha": None},
            {"sha": PREVIOUS_SOURCE[:12]},
            {"sha": "x" * 40},
        ):
            with (
                self.subTest(identity=identity),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                result, _, _, _ = run_installer(
                    Path(temp_dir),
                    previous_tag="legacy-build",
                    previous_version="codex-cli 0.154.0",
                    commit_sources={"legacy-build": identity},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("previous source baseline unavailable", result.stderr)
                self.assertNotIn("/compare/", result.stderr)

    @unittest.skipUnless(shutil.which("jq"), "jq needed for legacy identity lookup")
    def test_unavailable_target_identity_keeps_release_notes(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            result, _, _, _ = run_installer(
                Path(temp_dir),
                previous_tag="old-build",
                target_version="codex-cli 0.154.0",
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("target source identity unavailable", result.stderr)
            self.assertIn(f"/releases/tag/{TAG}", result.stderr)
            self.assertNotIn("/compare/", result.stderr)

    def test_without_jq_legacy_tag_comparison_requires_http_success(self) -> None:
        for failure in (False, True):
            for target_version in (
                f"codex-cli 0.163.0\nSource commit: {TARGET_SOURCE}\n",
                "codex-cli 0.154.0",
            ):
                with (
                    self.subTest(failure=failure, target_version=target_version),
                    tempfile.TemporaryDirectory() as temp_dir,
                ):
                    root = Path(temp_dir)
                    result, home_dir, _, _ = run_installer(
                        root,
                        previous_tag="old-build",
                        previous_version="codex-cli 0.154.0",
                        target_version=target_version,
                        without_jq=True,
                        comparison_failure=failure,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(os.readlink(home_dir / "current"), TAG)
                    self.assertIn(f"/releases/tag/{TAG}", result.stderr)
                    self.assertNotIn("curl:", result.stderr)
                    requests = (root / "requests.log").read_text().splitlines()
                    self.assertEqual(
                        [url for url in requests if "/compare/" in url],
                        [
                            f"https://api.github.com/repos/owner/repo/compare/old-build...{TAG}?per_page=100"
                        ],
                    )
                    if failure:
                        self.assertIn("comparison unavailable", result.stderr)
                        self.assertNotIn("/compare/", result.stderr)
                    else:
                        self.assertIn("summary unavailable without jq", result.stderr)
                        self.assertIn(f"/compare/old-build...{TAG}", result.stderr)

    def test_update_helper_preserves_custom_paths_and_repository(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            home_dir = root / "shake home '$not-a-command';"
            bin_dir = root / "bin with spaces '$still-not-a-command'"
            repo = "owner/repo '$x;touch nope'"
            result, _, _, helper_env = run_installer(
                root,
                home_dir=home_dir,
                bin_dir=bin_dir,
                repo=repo,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            helper = bin_dir / "codex-shake-update"
            update = subprocess.run(
                [str(helper)],
                capture_output=True,
                check=False,
                env={
                    **os.environ,
                    "CODEX_TEST_HELPER_ENV": str(helper_env),
                    "PATH": "/usr/bin:/bin",
                },
                text=True,
            )

            self.assertEqual(update.returncode, 0, update.stderr)
            self.assertEqual(
                helper_env.read_text(encoding="utf-8").splitlines(),
                [repo, str(home_dir), str(bin_dir)],
            )
            self.assertFalse((root / "not-a-command").exists())
            self.assertFalse((root / "still-not-a-command").exists())
            self.assertFalse((root / "nope").exists())

    def test_estimator_wrapper_requires_complete_release_payload(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, bin_dir, _ = run_installer(root, include_estimator=True)

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((bin_dir / "codex-shake-estimate").is_file())

    def test_refuses_real_directory_current_without_nesting(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            home_dir = root / "shake-home"
            current = home_dir / "current"
            current.mkdir(parents=True)
            (current / "keep-me").write_text("do not delete\n", encoding="utf-8")
            write_executable(
                current / "codex",
                '#!/bin/sh\nprintf "codex-cli 0.150.0\\n"\n',
            )

            result, _, _, _ = run_installer(root, home_dir=home_dir)

            self.assertNotEqual(result.returncode, 0)
            self.assertIn("not a symlink", result.stderr)
            self.assertTrue(current.is_dir())
            self.assertFalse(current.is_symlink())
            self.assertEqual(
                (current / "keep-me").read_text(encoding="utf-8"),
                "do not delete\n",
            )
            self.assertFalse((current / TAG).exists())
            self.assertFalse((root / "requests.log").exists())

    def test_refuses_regular_file_current(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            home_dir = root / "shake-home"
            home_dir.mkdir(parents=True)
            current = home_dir / "current"
            current.write_text("user file\n", encoding="utf-8")

            result, _, _, _ = run_installer(root, home_dir=home_dir)

            self.assertNotEqual(result.returncode, 0)
            self.assertIn("not a symlink", result.stderr)
            self.assertTrue(current.is_file())
            self.assertFalse(current.is_symlink())
            self.assertEqual(current.read_text(encoding="utf-8"), "user file\n")

    def test_replaces_dangling_current_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            home_dir = root / "shake-home"
            home_dir.mkdir(parents=True)
            (home_dir / "current").symlink_to("deleted-old-tag")

            result, _, _, _ = run_installer(root, home_dir=home_dir)

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((home_dir / "current").is_symlink())
            self.assertEqual(os.readlink(home_dir / "current"), TAG)

    def test_activation_fails_when_reported_release_tag_mismatches(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, _, _ = run_installer(
                root,
                target_version=(
                    "codex-cli 0.163.0\n"
                    f"Source commit: {TARGET_SOURCE}\n"
                    "Release tag: local-features-v0.154.0-r202609101200.0000000\n"
                ),
            )

            self.assertNotEqual(result.returncode, 0)
            self.assertIn("activation failed", result.stderr)

    def test_activation_fails_when_version_check_exits_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            result, _, bin_dir, _ = run_installer(
                root,
                target_version="codex-cli 0.163.0\n",
                target_version_exit=1,
            )

            self.assertNotEqual(result.returncode, 0)
            self.assertIn("activation failed", result.stderr)
            self.assertFalse((bin_dir / "codex-shake").exists())


class ShakeLocalInstallTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        # macOS temporary directories are behind a symlink.
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.sha = self._create_fixture_repo(self.repo)
        self.install_root = self.root / "installed"
        self.bin_dir = self.root / "bin"
        self.counter = self.root / "counter"
        self.artifact = self.root / "v8-artifact"
        self.artifact.write_text("verified fixture\n", encoding="utf-8")

    def _create_fixture_repo(self, repo: Path) -> str:
        subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
        subprocess.run(
            ["git", "-C", str(repo), "config", "user.email", "test@example.com"],
            check=True,
        )
        subprocess.run(
            ["git", "-C", str(repo), "config", "user.name", "Local Install Test"],
            check=True,
        )
        (repo / ".gitignore").write_text("codex-rs/target/\n", encoding="utf-8")
        codex_rs = repo / "codex-rs"
        (codex_rs / "tui" / "src").mkdir(parents=True)
        (codex_rs / "Cargo.toml").write_text(
            '[workspace.package]\nversion = "0.0.0"\n', encoding="utf-8"
        )
        (codex_rs / "tui" / "src" / "fork_update.rs").write_text(
            'pub(crate) const SHAKE_FEATURE_VERSION: &str = "0.4.0";\n',
            encoding="utf-8",
        )
        bench_dir = codex_rs / "docs" / "shake-bench"
        (bench_dir / "scripts").mkdir(parents=True)
        write_executable(
            bench_dir / "scripts" / "codex-shake-estimate",
            "#!/bin/sh\nexit 0\n",
        )
        (bench_dir / "scripts" / "shake-savings-estimate.py").write_text(
            "# stub\n", encoding="utf-8"
        )
        (bench_dir / "scripts" / "pricing_lib.py").write_text(
            "# stub\n", encoding="utf-8"
        )
        (bench_dir / "pricing.json").write_text("{}\n", encoding="utf-8")
        (bench_dir / "scripts" / "test_shake_savings_estimate.py").write_text(
            "print('fixture estimator test ran')\n",
            encoding="utf-8",
        )

        gh_scripts = repo / ".github" / "scripts"
        gh_scripts.mkdir(parents=True)
        write_executable(
            gh_scripts / "archive-release-symbols-and-strip-binaries.sh",
            textwrap.dedent(
                """\
                #!/usr/bin/env bash
                set -euo pipefail
                target="" archive_dir=""
                while (($# > 0)); do
                  case "$1" in
                    --target) target=$2; shift 2 ;;
                    --archive-dir) archive_dir=$2; shift 2 ;;
                    *) shift ;;
                  esac
                done
                printf 'symbols\\n' > "$archive_dir/codex-symbols-$target.tar.gz"
                """
            ),
        )

        scripts_dir = repo / "scripts"
        scripts_dir.mkdir(parents=True)
        write_executable(
            scripts_dir / "build_codex_package.py",
            textwrap.dedent(
                """\
                #!/usr/bin/env python3
                import argparse
                from pathlib import Path
                import shutil

                parser = argparse.ArgumentParser()
                parser.add_argument("--entrypoint-bin", required=True)
                parser.add_argument("--code-mode-host-bin", required=True)
                parser.add_argument("--package-dir", required=True)
                args, _ = parser.parse_known_args()

                stage = Path(args.package_dir)
                (stage / "bin").mkdir(parents=True, exist_ok=True)
                (stage / "codex-path").mkdir(parents=True, exist_ok=True)
                (stage / "codex-resources").mkdir(parents=True, exist_ok=True)
                (stage / "codex-package.json").write_text("{}", encoding="utf-8")
                shutil.copy2(args.entrypoint_bin, stage / "bin" / "codex")
                shutil.copy2(
                    args.code_mode_host_bin, stage / "bin" / "codex-code-mode-host"
                )
                rg = stage / "codex-path" / "rg"
                rg.write_text("#!/bin/sh\\nexit 0\\n", encoding="utf-8")
                rg.chmod(0o755)
                """
            ),
        )

        subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
        subprocess.run(
            ["git", "-C", str(repo), "commit", "-qm", "local install fixture"],
            check=True,
            env={**os.environ, "GIT_COMMITTER_DATE": "2026-10-21T12:00:00Z"},
        )
        return subprocess.check_output(
            ["git", "-C", str(repo), "rev-parse", "HEAD"], text=True
        ).strip()

    def _run_local_install(
        self,
        *extra_args: str,
        cargo_hook: str = "",
        wrong_activated_version: bool = False,
        host_target: str = "aarch64-apple-darwin",
        commitish: str = "HEAD",
        command: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[subprocess.CompletedProcess[str], Path]:
        tools = self.root / "tools"
        tools.mkdir(exist_ok=True)
        cargo_log = self.root / "cargo.log"
        write_executable(
            tools / "rustc",
            f"#!/bin/sh\nprintf 'host: {host_target}\\n'\n",
        )
        wrong_clause = (
            textwrap.dedent(
                """\
                case "\\$0" in
                  */current/codex)
                    printf 'codex-cli 0.163.0\\nShake feature version: 0.4.0\\nCLI build: local 0\\nSource commit: 0000000000000000000000000000000000000000\\nRelease tag: wrong-tag\\n'
                    exit 0
                    ;;
                esac
                """
            )
            if wrong_activated_version
            else ""
        )
        cargo_script = (
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            'if [[ "${1:-}" == -V ]]; then echo "cargo 1.99.1 (fixture)"; exit 0; fi\n'
            'printf \'%s\\n\' "$CODEX_FORK_RELEASE_TAG" >> "$LOCAL_TEST_CARGO_LOG"\n'
            "mkdir -p target/release\n"
            'build_rev=$(python3 "$LOCAL_TEST_IDENTITY_HELPER" describe "$CODEX_FORK_RELEASE_TAG")\n'
            "cat > target/release/codex <<EOF\n"
            "#!/bin/sh\n"
            'if [ "\\$1" = "-V" ]; then\n'
            "  printf 'codex-cli 0.163.0\\n'\n"
            "  exit 0\n"
            "fi\n"
            f"{wrong_clause}"
            "printf 'codex-cli 0.163.0\\nShake feature version: 0.4.0\\nCLI build: %s\\nSource commit: %s\\nRelease tag: %s\\n' \\\n"
            '  "$build_rev" "$CODEX_FORK_SOURCE_SHA" "$CODEX_FORK_RELEASE_TAG"\n'
            "EOF\n"
            "cat > target/release/codex-code-mode-host <<'HOST'\n"
            "#!/bin/sh\n"
            "exit 0\n"
            "HOST\n"
            "chmod 755 target/release/codex target/release/codex-code-mode-host\n"
            f"{cargo_hook}"
        )
        write_executable(tools / "cargo", cargo_script)
        env = {
            **os.environ,
            "PATH": str(tools) + os.pathsep + os.environ["PATH"],
            "XDG_CACHE_HOME": str(self.root / "cache"),
            "CODEX_SHAKE_HOME": str(self.install_root),
            "CODEX_SHAKE_BIN_DIR": str(self.bin_dir),
            "CODEX_SHAKE_BUILD_COUNTER": str(self.counter),
            "RUSTY_V8_ARCHIVE": str(self.artifact),
            "RUSTY_V8_SRC_BINDING_PATH": str(self.artifact),
            "LOCAL_TEST_CARGO_LOG": str(cargo_log),
            "LOCAL_TEST_IDENTITY_HELPER": str(IDENTITY_HELPER),
            **(extra_env or {}),
        }
        result = subprocess.run(
            command
            or [
                "bash",
                str(LOCAL_INSTALL_SCRIPT),
                "--repo",
                str(self.repo),
                "--version",
                "0.163.0",
                *extra_args,
                commitish,
            ],
            capture_output=True,
            check=False,
            env=env,
            text=True,
        )
        return result, cargo_log

    def work_dir(self, sha: str = "") -> Path:
        return self.root / "cache" / "rust-builds" / "codex" / (sha or self.sha)[:12]

    def commit_again(self) -> str:
        """Move the fixture repository to another commit and return the earlier one."""
        previous = self.sha
        (self.repo / "next.txt").write_text(previous, encoding="utf-8")
        git = ["git", "-C", str(self.repo)]
        subprocess.run([*git, "add", "."], check=True)
        subprocess.run([*git, "commit", "-qm", "next"], check=True)
        self.sha = subprocess.check_output(
            [*git, "rev-parse", "HEAD"], text=True
        ).strip()
        return previous

    def registered_worktrees(self) -> list[str]:
        listing = subprocess.check_output(
            ["git", "-C", str(self.repo), "worktree", "list", "--porcelain"], text=True
        )
        return [
            Path(line.removeprefix("worktree ")).parent.name
            for line in listing.splitlines()
            if line.startswith("worktree ")
        ][1:]

    def fail_build(self, *args: str) -> str:
        result, _ = self._run_local_install(*args, cargo_hook="exit 42\n")
        self.assertEqual(result.returncode, 42, result.stderr + result.stdout)
        return result.stdout + result.stderr

    def build(self, *args: str) -> str:
        result, _ = self._run_local_install(*args)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return result.stdout + result.stderr

    def test_successful_install_leaves_nothing_behind(self) -> None:
        self.build()

        self.assertTrue((self.install_root / "current" / "codex").exists())
        self.assertEqual(list(self.work_dir().parent.iterdir()), [])
        self.assertEqual(self.registered_worktrees(), [])

    def test_failed_build_is_kept_until_another_commit_builds(self) -> None:
        output = self.fail_build()
        failed = self.work_dir()
        self.assertTrue((failed / "src" / "codex-rs" / "target").is_dir())
        self.assertIn(f"kept at {failed}", output)
        self.assertIn(
            f"scripts/shake-local-install.sh --discard {self.sha[:12]}", output
        )

        # The same commit resumes in it.
        self.assertIn("resuming in existing worktree", self.fail_build())

        self.commit_again()
        self._run_local_install("--dry-run")
        self.assertTrue(failed.is_dir())
        # Even an interrupted `git worktree add`, which leaves a lock, goes.
        subprocess.run(
            ["git", "-C", str(self.repo), "worktree", "lock", str(failed / "src")],
            check=True,
        )
        self.assertIn(f"removed leftover {failed}", self.fail_build())
        self.assertFalse(failed.exists())
        self.assertEqual(self.registered_worktrees(), [self.sha[:12]])

    def test_sweep_removes_only_unused_directories_this_script_made(self) -> None:
        self.fail_build()
        busy = self.work_dir()
        base = busy.parent
        marker = (busy / ".shake-local-install").read_text(encoding="utf-8")

        def populate(path: Path, contents: str | None) -> Path:
            path.mkdir(parents=True)
            (path / "keep-me").write_text("data\n", encoding="utf-8")
            if contents is not None:
                (path / ".shake-local-install").write_text(contents, encoding="utf-8")
            return path

        kept = [
            populate(base / "0123456789ab", None),
            populate(base / "broken-marker", "not json"),
            populate(base / "list-marker", "[]"),
            # Marked, but not directly under the standard folder.
            populate(base / "group" / "nested", marker),
            populate(self.root / "cache" / "codex-shake-local" / "old", marker),
            populate(self.root / "elsewhere", marker),
        ]
        (base / "link").symlink_to(self.root / "elsewhere")
        (base / "file").write_text("file\n", encoding="utf-8")
        # A leftover's own symlinks are removed without following them.
        leftover = populate(base / "leftover", marker)
        (leftover / "link").symlink_to(self.root / "elsewhere")
        mine = self.root / "mine" / "src"
        subprocess.run(
            ["git", "-C", str(self.repo), "worktree", "add", "-q", "--detach", mine],
            check=True,
        )
        (leftover / "src").symlink_to(mine)
        self.commit_again()

        with (busy / ".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            output = self.build()
            self.assertIn(f"leaving {busy}: another build is using it", output)
            self.assertTrue((busy / "src" / "codex-rs" / "target").is_dir())
            self.assertCountEqual(self.registered_worktrees(), [busy.name, "mine"])

        self.assertFalse(leftover.exists())
        self.assertTrue((mine / "codex-rs").is_dir())
        for path in kept:
            self.assertTrue((path / "keep-me").is_file(), path)
        self.assertTrue((base / "link").is_symlink())
        self.assertTrue((base / "file").is_file())

        # Once the other build has ended, its directory is a leftover too.
        self.build()
        self.assertFalse(busy.exists())
        self.assertEqual(self.registered_worktrees(), ["mine"])

    def test_keep_worktree_survives_other_builds_until_discarded(self) -> None:
        self.build("--keep-worktree")
        kept = self.work_dir()
        self.assertTrue((kept / "src" / "codex-rs" / "target").is_dir())
        self.assertTrue((kept / "out" / "codex-aarch64-apple-darwin.tar.gz").is_file())
        previous = self.commit_again()
        self.build()
        self.assertTrue((kept / "src").is_dir())

        with (kept / ".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result, _ = self._run_local_install("--discard", commitish=previous)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("another build is using", result.stderr)
            self.assertTrue((kept / "src").is_dir())
        self._run_local_install("--dry-run", "--discard", commitish=previous)
        self.assertTrue((kept / "src").is_dir())

        for expected in (f"removed {kept}", f"nothing to remove at {kept}"):
            result, _ = self._run_local_install("--discard", commitish=previous)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(expected, result.stderr)
        self.assertEqual(self.registered_worktrees(), [])

    def test_kept_directory_stays_kept_when_rerun_without_the_flag(self) -> None:
        self.build("--keep-worktree")
        kept = self.work_dir()
        # A successful rerun, a failed one, and a release build of the commit.
        self.assertIn(f"kept {kept}", self.build())
        self.fail_build()
        self.build("--ci-identity", "287.2")
        self.assertTrue((kept / "src" / "codex-rs" / "target").is_dir())

        # Neither does a refused one, nor a build of another commit, which says so.
        (kept / "src" / "note.txt").write_text("edit\n", encoding="utf-8")
        self.refused_build("--ci-identity", "287.2")
        self.commit_again()
        self.assertRegex(self.build(), rf"kept {kept} \([0-9.]+ ?[KMG]\)")
        self.assertTrue((kept / "src" / "note.txt").is_file())

    def refused_build(self, *args: str) -> None:
        """The build cannot resume, and the message says what to do about it."""
        result, _ = self._run_local_install(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"--discard {self.sha[:12]}", result.stderr)
        self.assertNotIn("rerun the same command", result.stderr)

    def test_only_the_flag_keeps_a_directory(self) -> None:
        def edit_a_file(src: Path) -> None:
            (src / "note.txt").write_text("edit\n", encoding="utf-8")

        def interrupt_a_cleanup(src: Path) -> None:
            (src / "codex-rs" / "Cargo.toml").unlink()

        for change in (edit_a_file, interrupt_a_cleanup):
            with self.subTest(change=change.__name__):
                self.commit_again()
                self.fail_build()
                failed = self.work_dir()
                change(failed / "src")
                self.refused_build()
                self.commit_again()
                self.assertIn(f"removed leftover {failed}", self.build())
                self.assertFalse(failed.exists())

        # Another version cannot resume either, and does not keep it.
        self.commit_again()
        self.fail_build()
        failed = self.work_dir()
        self.refused_build("--version", "0.164.0")
        self.commit_again()
        self.build()
        self.assertFalse(failed.exists())

    def test_symlinks_in_the_work_directory_are_not_followed(self) -> None:
        self.fail_build()
        mine = self.root / "mine" / "src"
        subprocess.run(
            ["git", "-C", str(self.repo), "worktree", "add", "-q", "--detach", mine],
            check=True,
        )
        (mine / "note.txt").write_text("mine\n", encoding="utf-8")
        for name in ("out", "src"):
            path = self.work_dir() / name
            path.rename(self.root / f"moved-{name}")
            path.symlink_to(mine)
            for args in ((), ("--ci-identity", "287.2")):
                with self.subTest(name=name, args=args):
                    result, _ = self._run_local_install(*args)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f"{path} is a symlink", result.stderr)
            path.unlink()
        self.assertEqual((mine / "note.txt").read_text(encoding="utf-8"), "mine\n")

    def test_interrupted_setup_can_be_discarded(self) -> None:
        tools = self.root / "tools"
        tools.mkdir()
        # Killed as soon as the first directory inside the work directory exists.
        write_executable(
            tools / "mkdir",
            f'#!/bin/sh\n"{shutil.which("mkdir")}" "$@" || exit\n'
            'case "$2" in */rust-builds/codex/*/out) kill -9 "$PPID" ;; esac\n',
        )
        result, _ = self._run_local_install()
        self.assertEqual(result.returncode, -9, result.stderr)
        (tools / "mkdir").unlink()
        result, _ = self._run_local_install("--discard")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.work_dir().exists())

    def test_interrupted_worktree_add_names_discard(self) -> None:
        # Stops part way: a file incomplete and the new worktree still locked.
        tools = self.root / "tools"
        tools.mkdir()
        write_executable(
            tools / "git",
            textwrap.dedent(
                f"""\
                #!/usr/bin/env bash
                "{shutil.which("git")}" "$@" || exit
                [[ "$3 $4" == "worktree add" ]] || exit 0
                path=${{@: -2:1}}
                : > "$path/codex-rs/Cargo.toml"
                "{shutil.which("git")}" -C "$path" worktree lock "$path"
                exit 137
                """
            ),
        )
        self.refused_build()
        (tools / "git").unlink()
        self.refused_build()

        result, _ = self._run_local_install("--discard")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.registered_worktrees(), [])
        self.build()

    def test_local_install_does_not_delete_waiting_release_outputs(self) -> None:
        self.build("--ci-identity", "287.2")
        out = self.work_dir() / "out"
        archive = (out / "codex-aarch64-apple-darwin.tar.gz").read_bytes()

        result, _ = self._run_local_install()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("release outputs", result.stderr)
        self.assertIn("--discard", result.stderr)
        self.assertEqual(
            (out / "codex-aarch64-apple-darwin.tar.gz").read_bytes(), archive
        )
        self.assertFalse(self.install_root.exists())
        # The release build itself can be repeated.
        self.build("--ci-identity", "287.2")

    def test_unmarked_directory_in_the_standard_folder_is_not_used(self) -> None:
        self.work_dir().mkdir(parents=True)
        (self.work_dir() / "keep-me").write_text("data\n", encoding="utf-8")

        for args in ((), ("--discard",)):
            result, cargo_log = self._run_local_install(*args)
            self.assertNotEqual(result.returncode, 0)
            self.assertRegex(
                result.stderr, "not (made by|a work directory) this script"
            )
            self.assertTrue((self.work_dir() / "keep-me").is_file())
            self.assertFalse(cargo_log.exists())

    def test_custom_work_dir_keeps_outputs_and_is_never_removed(self) -> None:
        custom = self.root / "custom"
        self.build("--work-dir", str(custom))

        self.assertFalse((custom / "src").exists())
        self.assertTrue(
            (custom / "out" / "codex-aarch64-apple-darwin.tar.gz").is_file()
        )
        result, _ = self._run_local_install("--work-dir", str(custom), "--discard")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not removing it", result.stderr)
        self.assertTrue((custom / "out").is_dir())

    def test_ci_outputs_wait_for_the_caller(self) -> None:
        self.build("--ci-identity", "287.2")
        waiting = self.work_dir()
        self.assertFalse((waiting / "src").exists())
        self.assertEqual(self.registered_worktrees(), [])

        self.commit_again()
        self.assertIn("less than an hour old", self.build())
        self.assertTrue((waiting / "out").is_dir())

        receipt = waiting / "out" / "fork-release-receipt-aarch64-apple-darwin.json"
        abandoned = time.time() - 7200
        os.utime(receipt, (abandoned, abandoned))
        self.build()
        self.assertFalse(waiting.exists())

    def run_mac_fallback(
        self,
        *args: str,
        fail: str = "",
        cargo_hook: str = "",
        new_commit: bool = True,
    ) -> tuple[int, str]:
        """Run the release fallback with this machine standing in for the Mac.

        The build driver and build helpers are the real ones; GitHub, ssh and
        the recovery checks are stand-ins. `fail` names the step that fails.
        """
        scripts = self.repo / ".github" / "scripts"
        for source in (
            LOCAL_INSTALL_SCRIPT,
            MAC_FALLBACK_SCRIPT,
            IDENTITY_HELPER,
            IDENTITY_HELPER.with_name("fork-release-build.sh"),
        ):
            directory = scripts if ".github" in source.parts else self.repo / "scripts"
            shutil.copy2(source, directory)
        (self.repo / "codex-rs" / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.99.1"\n', encoding="utf-8"
        )
        write_executable(
            scripts / "fork-release-mac-recovery.sh",
            textwrap.dedent(
                """\
                #!/usr/bin/env bash
                set -euo pipefail
                here=$(cd "$(dirname "$0")" && pwd)
                echo "$1" >> "$STANDIN/log"
                case "$1" in
                  identity)
                    python3 "$here/fork-build-identity.py" allocate --repo-root "$REPO_ROOT" \\
                      --sha "$RELEASE_SHA" --version 0.163.0 --kind ci --run-number 287 --run-attempt 2 > "$OUTPUT"
                    printf 'source_version=0.163.0\\nstable_lineage=rust-v0.163.0\\n' >> "$OUTPUT" ;;
                  staging-tag) echo staging-mac-test ;;
                  verify-mac)
                    test -s "$MAC_OUT/codex-aarch64-apple-darwin.tar.gz"
                    cmp dist/codex-aarch64-apple-darwin.tar.gz "$MAC_OUT/codex-aarch64-apple-darwin.tar.gz" ;;
                  download-mac) cp -R "$STANDIN/draft" dist ;;
                esac
                [[ "$STANDIN_FAIL" != "$1" ]] || exit 1
                """
            ),
        )
        git = ["git", "-C", str(self.repo)]
        subprocess.run([*git, "add", "."], check=True)
        if new_commit:
            subprocess.run(
                [*git, "commit", "-qm", "tools", "--allow-empty"], check=True
            )
        self.sha = subprocess.check_output(
            [*git, "rev-parse", "HEAD"], text=True
        ).strip()

        tools = self.root / "tools"
        tools.mkdir(exist_ok=True)
        standin = Path(tempfile.mkdtemp(prefix="standin-", dir=self.root))
        self.draft = standin / "draft"
        (self.root / "tmp").mkdir(exist_ok=True)
        write_executable(
            tools / "ssh",
            '#!/usr/bin/env bash\nshift\ncd "$HOME"\nexec bash -c "$*"\n',
        )
        write_executable(
            tools / "gh",
            textwrap.dedent(
                """\
                #!/usr/bin/env bash
                set -euo pipefail
                case "$1 $2" in
                  "api --paginate") echo '[[]]' ;;
                  "api "*) printf '{"run_attempt": 2, "run_number": 287, "event": "push", "head_sha": "%s"}' "$RELEASE" ;;
                  "release create")
                    [[ "$STANDIN_FAIL" != upload ]] || exit 1
                    mkdir "$STANDIN/draft"
                    cp ./*.tar.gz ./*.json "$STANDIN/draft/" ;;
                  "workflow run") [[ "$STANDIN_FAIL" != dispatch ]] || exit 1 ;;
                  *) exit 1 ;;
                esac
                """
            ),
        )
        result, _ = self._run_local_install(
            cargo_hook=cargo_hook,
            command=[
                "bash",
                str(self.repo / "scripts" / MAC_FALLBACK_SCRIPT.name),
                "--run-id",
                "5",
                "--host",
                "mac",
                *args,
            ],
            extra_env={
                "HOME": str(self.root),
                "TMPDIR": str(self.root / "tmp"),
                "FORK_RELEASE_MAC_FALLBACK_DIR": str(
                    self.root / "tmp" / "fork-release-mac-fallback"
                ),
                "RELEASE": self.sha,
                "STANDIN": str(standin),
                "STANDIN_FAIL": fail,
                "MAC_OUT": str(self.work_dir() / "out"),
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": f"url.file://{self.repo}.insteadOf",
                "GIT_CONFIG_VALUE_0": "https://github.com/epsalmond/codex.git",
            },
        )
        return result.returncode, result.stdout + result.stderr

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_removes_both_copies_when_done(self) -> None:
        temp = self.root / "tmp"

        status, output = self.run_mac_fallback()
        self.assertEqual(status, 0, output)
        self.assertIn("staged; publish with:", output)
        self.assertEqual(len(list(self.draft.iterdir())), 3)
        self.assertEqual(list(self.work_dir().parent.iterdir()), [])
        self.assertEqual(self.registered_worktrees(), [])
        self.assertEqual(list(temp.iterdir()), [])

        # The local copy is gone by then, so the command must be printed.
        status, output = self.run_mac_fallback("--dispatch", fail="dispatch")
        self.assertNotEqual(status, 0, output)
        self.assertRegex(output, "gh workflow run .*mac_receipt_sha256=[0-9a-f]{64}")

        status, output = self.run_mac_fallback("--keep")
        self.assertEqual(status, 0, output)
        self.assertTrue((self.work_dir() / "src").is_dir())
        self.assertTrue((temp / "fork-release-mac-fallback" / "287.2").is_dir())

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_failure_keeps_the_last_good_copy(self) -> None:
        temp = self.root / "tmp"
        local = temp / "fork-release-mac-fallback" / "287.2"

        # Build failure: resumable on the Mac, with a command that works here.
        status, output = self.run_mac_fallback(cargo_hook="exit 42\n")
        self.assertEqual(status, 42, output)
        self.assertTrue((self.work_dir() / "src").is_dir())
        discard = f"--host mac --remote-repo repo --discard {self.sha[:12]}"
        self.assertIn(discard, output)
        self.assertEqual(list(temp.iterdir()), [])

        # Verification failure: the Mac still has the outputs.
        status, output = self.run_mac_fallback(fail="verify-mac")
        self.assertNotEqual(status, 0, output)
        self.assertTrue((self.work_dir() / "out").is_dir())
        self.assertIn(f"--host mac --discard {self.sha}", output)
        self.assertEqual(list(temp.iterdir()), [])

        # Upload or read-back failure: both machines still have the build.
        for step in ("download-mac", "upload"):
            status, output = self.run_mac_fallback(fail=step)
            self.assertNotEqual(status, 0, output)
            self.assertTrue((self.work_dir() / "out").is_dir())
            self.assertTrue((local / "dist").is_dir())
            self.assertIn(f"rm -r {local}", output)
            self.assertIn(f"--host mac --discard {self.sha}", output)

        # A retry keeps the verified copy until it has verified a new one.
        archive = local / "dist" / "codex-aarch64-apple-darwin.tar.gz"
        verified = archive.read_bytes()
        for failure in ({"cargo_hook": "exit 42\n"}, {"fail": "verify-mac"}):
            status, output = self.run_mac_fallback(new_commit=False, **failure)
            self.assertNotEqual(status, 0, output)
            self.assertEqual(archive.read_bytes(), verified)
            self.assertEqual([p.name for p in local.parent.iterdir()], ["287.2"])
        status, output = self.run_mac_fallback(new_commit=False)
        self.assertEqual(status, 0, output)
        self.assertEqual(list(temp.iterdir()), [])
        self.assertFalse(self.work_dir().exists())

        status, output = self.run_mac_fallback(fail="upload")
        self.assertNotEqual(status, 0, output)
        # A directory without the marker is not replaced.
        (local / ".fork-release-mac-fallback").unlink()
        status, output = self.run_mac_fallback()
        self.assertNotEqual(status, 0, output)
        self.assertIn("was not made by this script", output)
        self.assertTrue((local / "dist").is_dir())

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_runs_once_per_attempt(self) -> None:
        # The second run starts while the first one builds, with its environment.
        second = self.root / "second.log"
        script = self.repo / "scripts" / MAC_FALLBACK_SCRIPT.name
        status, output = self.run_mac_fallback(
            cargo_hook=f'bash "{script}" --run-id 5 --host mac > "{second}" 2>&1 '
            f'&& exit 1\necho "second run exited $?" >> "{second}"\n'
        )
        self.assertEqual(status, 0, output)
        log = second.read_text(encoding="utf-8")
        self.assertIn("another run is finishing 287.2", log)
        self.assertNotIn("building on mac", log)
        self.assertEqual(list((self.root / "tmp").iterdir()), [])

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_names_older_copies_of_the_run(self) -> None:
        base = self.root / "tmp" / "fork-release-mac-fallback"
        for revision in ("287.1", "286.1", "2875.1"):
            (base / revision).mkdir(parents=True)
            (base / revision / ".fork-release-mac-fallback").touch()

        status, output = self.run_mac_fallback()

        self.assertEqual(status, 0, output)
        self.assertRegex(output, rf"older copies .*: {base}/287\.1\n")
        self.assertEqual(
            sorted(p.name for p in base.iterdir()), ["286.1", "287.1", "2875.1"]
        )

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_leaves_a_directory_kept_on_the_mac(self) -> None:
        self.run_mac_fallback(cargo_hook="exit 42\n")
        self._run_local_install("--keep-worktree", cargo_hook="exit 42\n")

        status, output = self.run_mac_fallback(new_commit=False)

        self.assertEqual(status, 0, output)
        self.assertTrue((self.work_dir() / "src").is_dir())

    @unittest.skipUnless(
        shutil.which("jq") and shutil.which("sha256sum"), "the fallback needs both"
    )
    def test_mac_fallback_checks_the_copy_folder_before_building(self) -> None:
        temp = self.root / "tmp"
        temp.mkdir()
        cargo_log = self.root / "cargo.log"
        blocked = temp / "fork-release-mac-fallback"
        # A file in its place fails for every user, root included.
        blocked.write_text("", encoding="utf-8")
        status, output = self.run_mac_fallback()
        self.assertNotEqual(status, 0, output)
        self.assertIn(f"cannot write to {blocked}", output)
        self.assertFalse(cargo_log.exists())
        blocked.unlink()

        tools = self.root / "tools"
        write_executable(
            tools / "df",
            "#!/bin/sh\necho Filesystem 1024-blocks Used Available\necho disk 9 9 1000\n",
        )
        status, output = self.run_mac_fallback()
        self.assertNotEqual(status, 0, output)
        self.assertIn("free space", output)
        self.assertFalse(cargo_log.exists())
        self.assertEqual(list(temp.iterdir()), [])

    def test_cargo_output_stays_in_the_work_directory(self) -> None:
        log = self.root / "cargo-env"
        self._run_local_install(
            cargo_hook=f'printf "%s\\n" "$CARGO_TARGET_DIR" "$CARGO_BUILD_BUILD_DIR" > "{log}"\n'
        )

        target = str(self.work_dir() / "src" / "codex-rs" / "target")
        self.assertEqual(log.read_text(encoding="utf-8").splitlines(), [target, target])

    def test_mac_stays_awake_only_while_the_script_runs(self) -> None:
        tools = self.root / "tools"
        tools.mkdir()
        log = self.root / "caffeinate.log"
        # Like caffeinate -w, but reports the process it was tied to.
        write_executable(
            tools / "caffeinate",
            "#!/bin/sh\n"
            f'printf \'%s %s %s\\n\' "$1" "$2" "$(ps -o command= -p "$3")" >> "{log}"\n',
        )
        # Cargo starts later and waits for the stand-in to have reported.
        hook = f'for _ in $(seq 100); do [[ -s "{log}" ]] && break; sleep 0.1; done\n'
        self._run_local_install("--dry-run")
        self.assertFalse(log.exists())
        self._run_local_install(cargo_hook=hook)
        self.assertRegex(
            log.read_text(encoding="utf-8"),
            r"^-i -w bash .*shake-local-install\.sh .*\n$",
        )

        log.unlink()
        self._run_local_install("--no-activate", host_target="x86_64-unknown-linux-gnu")
        self.assertFalse(log.exists())

    def test_refuses_real_directory_current_before_build_and_dry_run(self) -> None:
        current = self.install_root / "current"
        current.mkdir(parents=True)
        (current / "keep-me").write_text("old build\n", encoding="utf-8")

        for extra_args in (("--dry-run",), ()):
            with self.subTest(extra_args=extra_args):
                result, cargo_log = self._run_local_install(*extra_args)

                self.assertNotEqual(result.returncode, 0)
                self.assertIn("not a symlink", result.stderr)
                self.assertTrue(current.is_dir())
                self.assertFalse(current.is_symlink())
                self.assertEqual(
                    [p.name for p in current.iterdir()],
                    ["keep-me"],
                )
                self.assertFalse(cargo_log.exists())
                self.assertFalse(self.counter.exists())

    def test_refuses_real_directory_current_created_during_build(self) -> None:
        hook = (
            f'mkdir -p "{self.install_root}/current"\n'
            f'printf "mid-build\\n" > "{self.install_root}/current/keep-me"\n'
        )
        result, _ = self._run_local_install(cargo_hook=hook)

        current = self.install_root / "current"
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not a symlink", result.stderr + result.stdout)
        self.assertTrue(current.is_dir())
        self.assertFalse(current.is_symlink())
        self.assertEqual([p.name for p in current.iterdir()], ["keep-me"])
        self.assertFalse((self.install_root / "last-local-deploy.json").exists())

    def test_no_activate_allows_real_directory_current(self) -> None:
        current = self.install_root / "current"
        current.mkdir(parents=True)
        (current / "keep-me").write_text("old build\n", encoding="utf-8")

        result, _ = self._run_local_install("--no-activate")

        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertTrue(current.is_dir())
        self.assertFalse(current.is_symlink())
        self.assertEqual([p.name for p in current.iterdir()], ["keep-me"])
        self.assertFalse((self.install_root / "last-local-deploy.json").exists())
        installed_dirs = [
            p for p in self.install_root.iterdir() if p.name != "current" and p.is_dir()
        ]
        self.assertEqual(len(installed_dirs), 1)
        self.assertTrue((installed_dirs[0] / "codex").exists())

    def test_activates_symlink_and_verifies_activated_version(self) -> None:
        self.install_root.mkdir(parents=True)
        (self.install_root / "current").symlink_to("deleted-previous-tag")

        result, _ = self._run_local_install()

        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        current = self.install_root / "current"
        self.assertTrue(current.is_symlink())
        activated_tag = os.readlink(current)
        self.assertNotEqual(activated_tag, "deleted-previous-tag")
        deploy = json.loads(
            (self.install_root / "last-local-deploy.json").read_text(encoding="utf-8")
        )
        self.assertEqual(deploy["oldTarget"], "deleted-previous-tag")
        self.assertEqual(deploy["newTarget"], activated_tag)
        self.assertEqual(deploy["sourceCommit"], self.sha[:12])
        version_out = subprocess.check_output(
            [str(current / "codex"), "--version"], text=True
        )
        self.assertIn(f"Release tag: {activated_tag}", version_out)
        self.assertIn(f"Source commit: {self.sha}", version_out)

    def test_ci_identity_packages_release_fallback_without_installing(self) -> None:
        self.install_root.mkdir(parents=True)
        (self.install_root / "current").symlink_to("previous-tag")

        result, cargo_log = self._run_local_install("--ci-identity", "287.2")

        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        expected = subprocess.check_output(
            [
                "python3",
                str(IDENTITY_HELPER),
                "allocate",
                "--repo-root",
                str(self.repo),
                "--sha",
                self.sha,
                "--version",
                "0.163.0",
                "--kind",
                "ci",
                "--run-number",
                "287",
                "--run-attempt",
                "2",
            ],
            text=True,
        )
        tag = next(
            line.removeprefix("release_tag=")
            for line in expected.splitlines()
            if line.startswith("release_tag=")
        )
        self.assertEqual(cargo_log.read_text(encoding="utf-8").splitlines(), [tag])
        # Official identity: no local counter, no install, current untouched.
        self.assertFalse(self.counter.exists())
        self.assertEqual(os.readlink(self.install_root / "current"), "previous-tag")
        self.assertEqual(
            sorted(p.name for p in self.install_root.iterdir()), ["current"]
        )
        out = self.work_dir() / "out"
        receipt = json.loads(
            (out / "fork-release-receipt-aarch64-apple-darwin.json").read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(receipt["release_tag"], tag)
        self.assertEqual(receipt["build_revision"], "287.2")
        self.assertEqual(receipt["source_sha"], self.sha)
        self.assertEqual(receipt["source_head"], self.sha)
        self.assertEqual(receipt["package_smoke"], "pass")
        self.assertEqual(receipt["estimator_test"], "pass")
        self.assertIn("fixture estimator test ran", result.stdout)
        self.assertEqual(receipt["cli_version"][2], "CLI build: 287.2")
        self.assertEqual(receipt["cli_version"][4], f"Release tag: {tag}")
        archive = out / "codex-aarch64-apple-darwin.tar.gz"
        self.assertEqual(
            receipt["package_sha256"], hashlib.sha256(archive.read_bytes()).hexdigest()
        )
        self.assertIn(f"fork-release-outputs={out}", result.stdout)

    def test_ci_identity_rejects_malformed_identity(self) -> None:
        result, cargo_log = self._run_local_install("--ci-identity", "287")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("RUN.ATTEMPT", result.stderr)
        self.assertFalse(cargo_log.exists())

    def test_post_activation_verification_fails_on_wrong_active_binary(self) -> None:
        result, _ = self._run_local_install(wrong_activated_version=True)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("activation failed", result.stderr + result.stdout)
        self.assertFalse((self.install_root / "last-local-deploy.json").exists())

    def test_refuses_regular_file_current(self) -> None:
        self.install_root.mkdir(parents=True)
        current = self.install_root / "current"
        current.write_text("user file\n", encoding="utf-8")

        result, cargo_log = self._run_local_install()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not a symlink", result.stderr)
        self.assertTrue(current.is_file())
        self.assertFalse(current.is_symlink())
        self.assertEqual(current.read_text(encoding="utf-8"), "user file\n")
        self.assertFalse(cargo_log.exists())
        self.assertFalse(self.counter.exists())

    def test_replaces_existing_directory_symlink_without_nesting(self) -> None:
        previous_dir = self.install_root / "previous-tag"
        previous_dir.mkdir(parents=True)
        (previous_dir / "keep-me").write_text("previous build\n", encoding="utf-8")
        (self.install_root / "current").symlink_to("previous-tag")

        result, _ = self._run_local_install()

        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        current = self.install_root / "current"
        self.assertTrue(current.is_symlink())
        activated_tag = os.readlink(current)
        self.assertNotEqual(activated_tag, "previous-tag")
        self.assertEqual([p.name for p in previous_dir.iterdir()], ["keep-me"])
        self.assertFalse((previous_dir / activated_tag).exists())


def run_installer(
    root: Path,
    *,
    tag: str | None = TAG,
    release_feed: str | None = None,
    home_dir: Path | None = None,
    bin_dir: Path | None = None,
    repo: str = "owner/repo",
    include_estimator: bool = False,
    previous_tag: str | None = None,
    comparison: dict | None = None,
    comparison_failure: bool = False,
    comparison_last_page: dict | None = None,
    comparison_last_page_failure: bool = False,
    without_jq: bool = False,
    previous_version: str = f"codex-cli 0.163.0\nSource commit: {PREVIOUS_SOURCE}\n",
    target_version: str = f"codex-cli 0.163.0\nSource commit: {TARGET_SOURCE}\n",
    target_version_exit: int = 0,
    commit_sources: dict | None = None,
) -> tuple[subprocess.CompletedProcess[str], Path, Path, Path]:
    fake_bin = root / "fake-bin"
    fake_bin.mkdir()
    write_executable(
        fake_bin / "uname",
        "#!/bin/sh\n"
        'case "$1" in\n'
        "  -s) printf 'Darwin\\n' ;;\n"
        "  -m) printf 'arm64\\n' ;;\n"
        "esac\n",
    )
    archive = root / ASSET
    archive.write_bytes(b"test archive")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    checksum = root / "SHA256SUMS"
    checksum.write_text(f"{digest}  {ASSET}\n", encoding="utf-8")
    helper_env = root / "helper-env.txt"

    write_executable(
        fake_bin / "curl",
        textwrap.dedent(
            f"""\
            #!/bin/sh
            url=""
            output=""
            previous=""
            for arg in "$@"; do
              case "$arg" in https://*) url="$arg" ;; esac
              if [ "$previous" = "-o" ]; then output="$arg"; fi
              previous="$arg"
            done
            printf '%s\\n' "$url" >> "$CODEX_TEST_REQUEST_LOG"
            case "$url" in
              https://api.github.com/*/commits/*)
                ref=${{url##*/}}
                # Missing tag fixtures model unpublished local builds.
                body=$(printf '%s' "$CODEX_TEST_COMMIT_SOURCES" | jq -er --arg ref "$ref" '.[$ref]') || {{
                  printf 'curl: (22) The requested URL returned error: 404\\n' >&2
                  exit 22
                }}
                printf '%s\\n' "$body"
                ;;
              https://api.github.com/*/compare/*)
                if [ "$CODEX_TEST_COMPARISON_FAILURE" = 1 ]; then
                  printf 'curl: (22) The requested URL returned error: 404\\n' >&2
                  exit 22
                fi
                case "$url" in
                  *'&page='*)
                    if [ "$CODEX_TEST_LAST_PAGE_FAILURE" = 1 ]; then
                      printf 'curl: (22) The requested URL returned error: 404\\n' >&2
                      exit 22
                    fi
                    printf '%s\\n' "$CODEX_TEST_LAST_PAGE" > "${{output:-/dev/stdout}}"
                    ;;
                  *) printf '%s\\n' "$CODEX_TEST_COMPARISON" > "${{output:-/dev/stdout}}" ;;
                esac
                ;;
              https://api.github.com/*/releases*)
                printf '%s\\n' "$CODEX_TEST_RELEASE_FEED"
                ;;
              https://github.com/*/releases/download/*/{ASSET}) cp "$CODEX_TEST_ARCHIVE" "$output" ;;
              https://github.com/*/releases/download/*/SHA256SUMS) cp "$CODEX_TEST_CHECKSUM" "$output" ;;
              *) exit 22 ;;
            esac
            """,
        ),
    )
    estimator_payload = (
        textwrap.dedent(
            """\
            cat > "$destination/codex-shake-estimate" <<'ESTIMATOR'
            #!/bin/sh
            exit 0
            ESTIMATOR
            : > "$destination/shake-savings-estimate.py"
            : > "$destination/pricing_lib.py"
            : > "$destination/pricing.json"
            chmod 755 "$destination/codex-shake-estimate"
            """
        )
        if include_estimator
        else ""
    )
    write_executable(
        fake_bin / "tar",
        textwrap.dedent(
            """\
            #!/bin/sh
            destination=""
            previous=""
            for arg in "$@"; do
              if [ "$previous" = "-C" ]; then destination="$arg"; fi
              previous="$arg"
            done
            mkdir -p "$destination"
            cat > "$destination/codex" <<'CODEX'
            #!/bin/sh
            if [ "$1" = "--version" ]; then
              printf '%s\\n' "$CODEX_TEST_TARGET_VERSION"
              exit "$CODEX_TEST_TARGET_VERSION_EXIT"
            elif [ "$1" = "update" ]; then
              printf '%s\\n' "$CODEX_SHAKE_REPO" "$CODEX_SHAKE_HOME" "$CODEX_SHAKE_BIN_DIR" > "$CODEX_TEST_HELPER_ENV"
            fi
            CODEX
            cat > "$destination/codex-code-mode-host" <<'HOST'
            #!/bin/sh
            exit 0
            HOST
            chmod 755 "$destination/codex" "$destination/codex-code-mode-host"
            """,
        )
        + estimator_payload,
    )

    use_default_home = home_dir is None
    use_default_bin = bin_dir is None
    if use_default_home:
        home_dir = root / "home" / ".local" / "share" / "codex-shake"
    if use_default_bin:
        bin_dir = root / "home" / ".local" / "bin"
    home_dir.parent.mkdir(parents=True, exist_ok=True)
    bin_dir.parent.mkdir(parents=True, exist_ok=True)

    if previous_tag is not None:
        assert home_dir is not None
        previous_dir = home_dir / previous_tag
        previous_dir.mkdir(parents=True)
        write_executable(
            previous_dir / "codex",
            '#!/bin/sh\nprintf "%s\\n" "$CODEX_TEST_PREVIOUS_VERSION"\n',
        )
        (home_dir / "current").symlink_to(previous_tag)

    # A real PATH without jq exercises the POSIX fallback, even on hosts where
    # jq is installed globally. All network/extraction tools remain fixtures.
    test_path = f"{fake_bin}:/usr/bin:/bin"
    if without_jq:
        for name in [
            "mkdir",
            "cp",
            "sha256sum",
            "cut",
            "sed",
            "mktemp",
            "rm",
            "mv",
            "ln",
            "chmod",
            "grep",
            "readlink",
            "awk",
            "sort",
            "tail",
            "tr",
            "cat",
        ]:
            tool = shutil.which(name, path="/usr/bin:/bin")
            assert tool is not None, name
            (fake_bin / name).symlink_to(tool)
        test_path = str(fake_bin)

    env = {
        key: value
        for key, value in os.environ.items()
        if key not in {"CODEX_SHAKE_HOME", "CODEX_SHAKE_BIN_DIR", "CODEX_SHAKE_TAG"}
    }
    env.update(
        {
            "CODEX_SHAKE_REPO": repo,
            "CODEX_TEST_ARCHIVE": str(archive),
            "CODEX_TEST_CHECKSUM": str(checksum),
            "CODEX_TEST_HELPER_ENV": str(helper_env),
            "CODEX_TEST_REQUEST_LOG": str(root / "requests.log"),
            "CODEX_TEST_PREVIOUS_VERSION": previous_version,
            "CODEX_TEST_TARGET_VERSION": target_version,
            "CODEX_TEST_TARGET_VERSION_EXIT": str(target_version_exit),
            "CODEX_TEST_COMMIT_SOURCES": json.dumps(commit_sources or {}),
            "CODEX_TEST_COMPARISON": json.dumps(comparison or {}),
            "CODEX_TEST_COMPARISON_FAILURE": "1" if comparison_failure else "0",
            "CODEX_TEST_LAST_PAGE": json.dumps(comparison_last_page or {}),
            "CODEX_TEST_LAST_PAGE_FAILURE": "1"
            if comparison_last_page_failure
            else "0",
            "HOME": str(root / "home"),
            "PATH": test_path,
        }
    )
    if tag is not None:
        env["CODEX_SHAKE_TAG"] = tag
    if release_feed is not None:
        env["CODEX_TEST_RELEASE_FEED"] = release_feed
    if not use_default_home:
        env["CODEX_SHAKE_HOME"] = str(home_dir)
    if not use_default_bin:
        env["CODEX_SHAKE_BIN_DIR"] = str(bin_dir)
    result = subprocess.run(
        ["/bin/sh", str(INSTALL_SCRIPT)],
        capture_output=True,
        check=False,
        env=env,
        text=True,
    )
    return result, home_dir, bin_dir, helper_env


def write_executable(path: Path, contents: str) -> None:
    path.write_text(contents, encoding="utf-8")
    path.chmod(0o755)


if __name__ == "__main__":
    unittest.main()
