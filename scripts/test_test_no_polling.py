"""Unit tests for scripts/test_no_polling.py selection and environment validation."""

from __future__ import annotations

import unittest

import test_no_polling as runner


SAMPLE_SELECTION = (
    runner.SelectedTest("codex-core", "all", "suite::alpha", "core"),
    runner.SelectedTest("codex-app-server", "all", "suite::beta", "app-server"),
)


def make_inventory(
    entries: list[tuple[str, str, str, bool, str]],
) -> dict[str, object]:
    suites: dict[str, dict[str, object]] = {}
    for package, binary, name, ignored, status in entries:
        key = f"{package}::{binary}"
        suite = suites.setdefault(
            key,
            {
                "package-name": package,
                "binary-name": binary,
                "testcases": {},
            },
        )
        testcases = suite["testcases"]
        assert isinstance(testcases, dict)
        testcases[name] = {
            "ignored": ignored,
            "filter-match": {"status": status},
        }
    return {"rust-suites": suites}


class TestNoPollingValidator(unittest.TestCase):
    def test_selected_tests_are_unique_and_non_empty(self) -> None:
        keys = runner.expected_test_keys()
        self.assertGreater(len(keys), 0)
        self.assertEqual(len(keys), len(runner.SELECTED_TESTS))
        expr = runner.build_filter_expression()
        self.assertIn("package(=codex-core)", expr)
        self.assertIn("package(=codex-app-server)", expr)

    def test_inventory_validation_accepts_exact_match(self) -> None:
        payload = make_inventory(
            [
                ("codex-core", "all", "suite::alpha", False, "matches"),
                ("codex-core", "all", "suite::other", False, "mismatch"),
                ("codex-app-server", "all", "suite::beta", False, "matches"),
            ]
        )
        matched = runner.validate_inventory(payload, SAMPLE_SELECTION)
        self.assertEqual(
            matched,
            {
                ("codex-core", "all", "suite::alpha"),
                ("codex-app-server", "all", "suite::beta"),
            },
        )

    def test_inventory_validation_rejects_missing_unexpected_and_ignored(self) -> None:
        missing_payload = make_inventory(
            [("codex-core", "all", "suite::alpha", False, "matches")]
        )
        with self.assertRaisesRegex(runner.SuiteValidationError, "missing 1"):
            runner.validate_inventory(missing_payload, SAMPLE_SELECTION)

        unexpected_payload = make_inventory(
            [
                ("codex-core", "all", "suite::alpha", False, "matches"),
                ("codex-core", "all", "suite::extra", False, "matches"),
                ("codex-app-server", "all", "suite::beta", False, "matches"),
            ]
        )
        with self.assertRaisesRegex(runner.SuiteValidationError, "unexpected"):
            runner.validate_inventory(unexpected_payload, SAMPLE_SELECTION)

        ignored_payload = make_inventory(
            [
                ("codex-core", "all", "suite::alpha", True, "matches"),
                ("codex-app-server", "all", "suite::beta", False, "matches"),
            ]
        )
        with self.assertRaisesRegex(runner.SuiteValidationError, "#\\[ignore\\]"):
            runner.validate_inventory(ignored_payload, SAMPLE_SELECTION)

        empty_payload = make_inventory([])
        with self.assertRaisesRegex(runner.SuiteValidationError, "zero tests"):
            runner.validate_inventory(empty_payload, SAMPLE_SELECTION)

    def test_environment_validation_rejects_skip_producing_envs(self) -> None:
        runner.validate_environment({}, platform_name="linux")
        runner.validate_environment(
            {"CODEX_TEST_ENVIRONMENT": "local"}, platform_name="darwin"
        )

        with self.assertRaisesRegex(runner.SuiteValidationError, "Unix host"):
            runner.validate_environment({}, platform_name="win32")

        with self.assertRaisesRegex(
            runner.SuiteValidationError, "CODEX_SANDBOX_NETWORK_DISABLED"
        ):
            runner.validate_environment(
                {"CODEX_SANDBOX_NETWORK_DISABLED": "1"}, platform_name="linux"
            )

        with self.assertRaisesRegex(runner.SuiteValidationError, "seatbelt"):
            runner.validate_environment(
                {"CODEX_SANDBOX": "seatbelt"}, platform_name="darwin"
            )

        with self.assertRaisesRegex(
            runner.SuiteValidationError, "CODEX_TEST_ENVIRONMENT"
        ):
            runner.validate_environment(
                {"CODEX_TEST_ENVIRONMENT": "wine-exec"}, platform_name="linux"
            )

        with self.assertRaisesRegex(
            runner.SuiteValidationError, "CODEX_TEST_REMOTE_ENV"
        ):
            runner.validate_environment(
                {"CODEX_TEST_REMOTE_ENV": "1"}, platform_name="linux"
            )

    def test_build_test_env_scrubs_credentials_and_enforces_stack(self) -> None:
        env = runner.build_test_env(
            {
                "PATH": "/usr/bin",
                "OPENAI_API_KEY": "sk-secret",
                "CODEX_API_KEY": "sk-codex",
                "CODEX_ACCESS_TOKEN": "at-secret",
                "OPENAI_BASE_URL": "https://api.openai.com/v1",
                "OPENAI_FEDERATION_RULE_ID": "rule-secret",
                "CODEX_HOME": "/home/user/.codex",
                "RUST_MIN_STACK": "8388608",
            }
        )
        for scrubbed in runner.SCRUBBED_ENV_VARS:
            self.assertNotIn(scrubbed, env)
        self.assertEqual(env["RUST_MIN_STACK"], runner.RUST_MIN_STACK)
        self.assertEqual(env["NEXTEST_PROFILE"], runner.DEFAULT_NEXTEST_PROFILE)
        self.assertEqual(env["PATH"], "/usr/bin")

    def test_prerequisite_build_command_matches_platform(self) -> None:
        linux_cmd = runner.prerequisite_build_command("linux")
        self.assertIn("codex-code-mode-host", linux_cmd)
        self.assertIn("codex-linux-sandbox", linux_cmd)

        mac_cmd = runner.prerequisite_build_command("darwin")
        self.assertIn("codex-code-mode-host", mac_cmd)
        self.assertNotIn("codex-linux-sandbox", mac_cmd)


if __name__ == "__main__":
    unittest.main()
