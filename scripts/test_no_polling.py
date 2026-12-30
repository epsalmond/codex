#!/usr/bin/env python3
"""Run the quota-free local-mock anti-polling regression suite.

This script validates that:
1. Its own selection-validation unit tests pass.
2. The host environment will not silently skip any selected anti-polling tests.
3. Required workspace helper binaries (`codex-code-mode-host`, and
   `codex-linux-sandbox` on Linux) are built.
4. `cargo nextest list` resolves the exact expected test inventory with zero
   missing, ignored, or unexpected cases.
5. `cargo nextest run` executes every selected case with `--no-tests=fail`,
   `--no-fail-fast`, `--retries 0`, `RUST_MIN_STACK=16777216`, and scrubbed
   hosted-API credentials so no real model quota can be consumed.
"""

from __future__ import annotations

import argparse
from collections import defaultdict
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from typing import Mapping
import unittest


REPO_ROOT = Path(__file__).resolve().parents[1]
CODEX_RS_DIR = REPO_ROOT / "codex-rs"
RUST_MIN_STACK = "16777216"  # 16 MiB; matches root justfile.
DEFAULT_NEXTEST_PROFILE = "local"

SCRUBBED_ENV_VARS: tuple[str, ...] = (
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_BASE_URL",
    "OPENAI_ORG_ID",
    "OPENAI_PROJECT_ID",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_IDENTITY_TOKEN_SOURCE",
    "OPENAI_SPIFFE_AUDIENCE",
    "OPENAI_SPIFFE_ID",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    "CODEX_HOME",
)


@dataclass(frozen=True)
class SelectedTest:
    package: str
    binary: str
    name: str
    category: str


SELECTED_TESTS: tuple[SelectedTest, ...] = (
    # Native process completion & polling-tool guards (codex-core)
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::native_completion_is_appended_in_the_active_turn_without_stdin::success",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::native_completion_is_appended_in_the_active_turn_without_stdin::nonzero",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::v2_idle",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::v2_final_boundary",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::v2_pause_resume",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::v2_reject_compact_resume",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::intentional_close",
        "native-process-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::write_stdin_empty_poll_refused_under_automatic_completion",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::write_stdin_input_and_tty_poll_still_work_under_automatic_completion",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::nested_write_stdin_empty_poll_still_works_under_automatic_completion",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::wake_mode_root_rejects_idle_sleeps_and_code_mode_timers_and_delivers_real_completion",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::wake_mode_child_and_parent_reject_idle_delays_before_real_child_report",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::explicit_polling_mode_preserves_sleep_and_code_mode_timers::_keep_polling_tools_expects",
        "polling-tool-guards",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::polling_tools_tests::explicit_polling_mode_preserves_sleep_and_code_mode_timers::_agent_polling_enabled_expects",
        "polling-tool-guards",
    ),
    # Native cell completion & owned child completion (codex-core)
    SelectedTest(
        "codex-core",
        "all",
        "suite::async_cell_completion_tests::idle_root_wakes_once_on_cell_completion",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::async_cell_completion_tests::paused_root_holds_cell_completion_for_next_message",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::async_cell_completion_tests::interrupt_publishes_cancelled_cell_completion_once",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_root_sleeps_until_child_reports",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wait_agent_mode_polls_while_child_runs",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::owned_completion_tests::child_retains_owned_helper_until_one_terminal_report::live_producer",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::owned_completion_tests::child_retains_owned_helper_until_one_terminal_report::pending_terminal",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::owned_completion_tests::interrupted_child_retains_running_helper_then_allows_eviction_after_exit",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::cell_completion_tests::v2_child_cell_completion_reports_through_assignment",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::cell_completion_tests::v2_child_terminal_report_is_rejected_while_it_owns_pending_work::final_rejected_while_cell_pending",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::cell_completion_tests::v2_child_terminal_report_is_rejected_while_it_owns_pending_work::blocked_rejected_while_cell_pending",
        "cell-and-owned-completion",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::cell_completion_tests::v2_child_terminal_report_is_rejected_while_it_owns_pending_work::final_accepted_without_pending_work",
        "cell-and-owned-completion",
    ),
    # Nested wake & composed wake chains (codex-core)
    SelectedTest(
        "codex-core",
        "all",
        "suite::subagent_notifications::nested_process_wake_tests::nested_process_completion_wakes_grandchild_child_and_root_then_drains",
        "nested-wake",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::subagent_notifications::nested_wake_tests::nested_wake_reloads_waiting_parent_after_grandchild_report",
        "nested-wake",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::subagent_notifications::nested_wake_tests::nested_wake_reports_final_child_result_to_root_once",
        "nested-wake",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::subagent_notifications::exec_nested_wake_tests::exec_root_keeps_polling_while_thread_spawn_descendants_wake",
        "nested-wake",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::subagent_notifications::code_mode_wake_tests::wake_mode_code_mode_child_request_gets_exec_terminate_and_clock_but_hides_polling",
        "nested-wake",
    ),
    # Race, interruption & suspension (codex-core)
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::explicit_root_turn_inside_a_starting_idle_wake_steers_into_it_and_delivers_once",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::explicit_root_turn_replaces_a_wake_held_past_the_wait_and_the_wake_aborts_cleanly",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::wake_held_before_bind_yields_to_explicit_input_that_bound_first",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::wake_held_before_bind_cannot_bind_after_explicit_input_replaced_it",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::unified_exec::async_process_completion_tests::idle_tests::explicit_turn_that_fails_after_taking_over_a_wake_gives_its_assignment_back",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_reports_after_final_answer_start_one_wake_turn::one_report",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_reports_after_final_answer_start_one_wake_turn::two_near_simultaneous_reports",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_interrupt_holds_reports_until_next_user_message",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_steered_message_clears_pause",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::agent_wake::wake_mode_interrupt_at_wake_turn_start_keeps_report",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::abort_tasks::graceful_suspend_preserves_a_finishing_child_result::result_arrives_during_suspend",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::abort_tasks::graceful_suspend_preserves_a_finishing_child_result::result_wakes_idle_root",
        "race-interrupt-suspend",
    ),
    SelectedTest(
        "codex-core",
        "all",
        "suite::abort_tasks::graceful_suspend_preserves_a_finishing_child_result::fence_wins_before_wake_registration",
        "race-interrupt-suspend",
    ),
    # App-server same-turn polling guard (codex-app-server)
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::direct_checks",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::nested_code_mode_checks",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::changed_target_continues",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::parallel_code_mode_continues",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::parallel_direct_continues",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::malformed_nested_resets",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::unsupported_code_mode_continues",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::unregistered_tool_resets",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_same_turn_without_goal::real_process_checks",
        "polling-guard",
    ),
    SelectedTest(
        "codex-app-server",
        "all",
        "suite::v2::polling_guard::polling_guard_preserves_input_queued_before_the_fourth_check",
        "polling-guard",
    ),
)


class SuiteValidationError(RuntimeError):
    """Raised when the host environment or nextest inventory is invalid."""


def expected_test_keys(
    selected: tuple[SelectedTest, ...] = SELECTED_TESTS,
) -> set[tuple[str, str, str]]:
    keys = {(item.package, item.binary, item.name) for item in selected}
    if len(keys) != len(selected):
        raise SuiteValidationError("Duplicate test entries in SELECTED_TESTS")
    return keys


def build_filter_expression(
    selected: tuple[SelectedTest, ...] = SELECTED_TESTS,
) -> str:
    if not selected:
        raise SuiteValidationError("SELECTED_TESTS must not be empty")
    grouped: dict[tuple[str, str], list[str]] = defaultdict(list)
    for item in selected:
        grouped[(item.package, item.binary)].append(item.name)

    clauses: list[str] = []
    for (package, binary), names in grouped.items():
        test_clauses = " | ".join(f"test(={name})" for name in names)
        clauses.append(f"(package(={package}) & binary(={binary}) & ({test_clauses}))")
    return " | ".join(clauses)


def validate_environment(
    env: Mapping[str, str],
    platform_name: str = sys.platform,
) -> None:
    """Reject platforms or env settings that cause silent skips."""
    if platform_name == "win32":
        raise SuiteValidationError(
            "just test-no-polling requires a Unix host (Linux or macOS): "
            "selected POSIX fixtures (nested_process_wake_tests and "
            "polling_tools_tests) are unavailable or skipped on Windows."
        )
    if "CODEX_SANDBOX_NETWORK_DISABLED" in env:
        raise SuiteValidationError(
            "CODEX_SANDBOX_NETWORK_DISABLED is set; local loopback mock server "
            "tests would silently skip via skip_if_no_network!."
        )
    if env.get("CODEX_SANDBOX") == "seatbelt":
        raise SuiteValidationError(
            "CODEX_SANDBOX=seatbelt is set; polling-tool tests would silently "
            "skip via skip_if_sandbox!."
        )
    test_env = env.get("CODEX_TEST_ENVIRONMENT", "").strip()
    if test_env and test_env != "local":
        raise SuiteValidationError(
            f"CODEX_TEST_ENVIRONMENT={test_env!r} is unsupported for "
            "just test-no-polling; remote/wine environments skip native fixtures."
        )
    remote_env = env.get("CODEX_TEST_REMOTE_ENV", "").strip()
    if remote_env:
        raise SuiteValidationError(
            f"CODEX_TEST_REMOTE_ENV={remote_env!r} is unsupported for "
            "just test-no-polling; remote environments skip native fixtures."
        )


def build_test_env(base_env: Mapping[str, str]) -> dict[str, str]:
    env = dict(base_env)
    for var in SCRUBBED_ENV_VARS:
        env.pop(var, None)
    try:
        current_stack = int(env.get("RUST_MIN_STACK", "0"))
    except ValueError:
        current_stack = 0
    if current_stack < int(RUST_MIN_STACK):
        env["RUST_MIN_STACK"] = RUST_MIN_STACK
    env.setdefault("NEXTEST_PROFILE", DEFAULT_NEXTEST_PROFILE)
    return env


def prerequisite_build_command(platform_name: str = sys.platform) -> list[str]:
    cmd = [
        "cargo",
        "build",
        "-p",
        "codex-code-mode-host",
        "--bin",
        "codex-code-mode-host",
    ]
    if platform_name.startswith("linux"):
        cmd.extend(["-p", "codex-linux-sandbox", "--bin", "codex-linux-sandbox"])
    return cmd


def nextest_target_args(
    selected: tuple[SelectedTest, ...] = SELECTED_TESTS,
) -> list[str]:
    packages: list[str] = []
    binaries: list[str] = []
    for item in selected:
        if item.package not in packages:
            packages.append(item.package)
        if item.binary not in binaries:
            binaries.append(item.binary)
    args: list[str] = []
    for package in packages:
        args.extend(["-p", package])
    for binary in binaries:
        args.extend(["--test", binary])
    return args


def validate_inventory(
    payload: Mapping[str, object],
    selected: tuple[SelectedTest, ...] = SELECTED_TESTS,
) -> set[tuple[str, str, str]]:
    """Verify nextest resolved the exact expected test set with no ignores."""
    expected = expected_test_keys(selected)
    if not expected:
        raise SuiteValidationError("Expected test inventory must not be empty")

    rust_suites = payload.get("rust-suites")
    if not isinstance(rust_suites, Mapping):
        raise SuiteValidationError(
            "cargo nextest list JSON output did not contain a rust-suites map"
        )

    matched: set[tuple[str, str, str]] = set()
    ignored_selected: list[tuple[str, str, str]] = []

    for suite in rust_suites.values():
        if not isinstance(suite, Mapping):
            continue
        package = suite.get("package-name")
        binary = suite.get("binary-name")
        testcases = suite.get("testcases")
        if (
            not isinstance(package, str)
            or not isinstance(binary, str)
            or not isinstance(testcases, Mapping)
        ):
            continue
        for test_name, meta in testcases.items():
            if not isinstance(test_name, str) or not isinstance(meta, Mapping):
                continue
            filter_match = meta.get("filter-match")
            if (
                isinstance(filter_match, Mapping)
                and filter_match.get("status") != "matches"
            ):
                continue
            key = (package, binary, test_name)
            if meta.get("ignored") is True:
                ignored_selected.append(key)
            matched.add(key)

    missing = sorted(expected - matched)
    unexpected = sorted(matched - expected)
    ignored_selected.sort()

    problems: list[str] = []
    if not matched:
        problems.append("selection matched zero tests")
    if missing:
        formatted = "\n  ".join(f"{p}::{b} {n}" for p, b, n in missing)
        problems.append(f"missing {len(missing)} expected test(s):\n  {formatted}")
    if unexpected:
        formatted = "\n  ".join(f"{p}::{b} {n}" for p, b, n in unexpected)
        problems.append(f"matched {len(unexpected)} unexpected test(s):\n  {formatted}")
    if ignored_selected:
        formatted = "\n  ".join(f"{p}::{b} {n}" for p, b, n in ignored_selected)
        problems.append(
            f"{len(ignored_selected)} selected test(s) are marked #[ignore]:\n  {formatted}"
        )

    if problems:
        raise SuiteValidationError(
            "Anti-polling test inventory validation failed:\n" + "\n".join(problems)
        )
    return matched


def run_self_tests() -> int:
    loader = unittest.TestLoader()
    suite = loader.discover(
        start_dir=str(Path(__file__).resolve().parent),
        pattern="test_test_no_polling.py",
    )
    if suite.countTestCases() == 0:
        print(
            "error: no selection-validator unit tests discovered in scripts/test_test_no_polling.py",
            file=sys.stderr,
        )
        return 1
    runner = unittest.TextTestRunner(stream=sys.stderr, verbosity=2)
    result = runner.run(suite)
    return 0 if result.wasSuccessful() else 1


def check_required_tools() -> None:
    if shutil.which("cargo") is None:
        raise SuiteValidationError("cargo is not installed or not on PATH")
    probe = subprocess.run(
        ["cargo", "nextest", "--version"],
        cwd=CODEX_RS_DIR,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if probe.returncode != 0:
        raise SuiteValidationError(
            "cargo-nextest is required (`cargo install --locked cargo-nextest`): "
            + probe.stderr.strip()
        )


def parse_args(argv: list[str]) -> tuple[argparse.Namespace, list[str]]:
    parser = argparse.ArgumentParser(
        description="Run the quota-free local-mock anti-polling regression suite.",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="Print the selected test inventory and exit without compiling or running.",
    )
    parser.add_argument(
        "--check-env",
        action="store_true",
        help="Run selection-validator self-tests and environment checks, then exit.",
    )
    parser.add_argument(
        "--skip-self-test",
        action="store_true",
        help="Skip running scripts/test_test_no_polling.py before nextest.",
    )
    parser.add_argument(
        "--skip-build-prereqs",
        action="store_true",
        help="Skip building prerequisite workspace helper binaries before nextest.",
    )
    args, extra = parser.parse_known_args(argv)
    if extra and extra[0] == "--":
        extra = extra[1:]
    return args, extra


def main(argv: list[str] | None = None) -> int:
    args, extra_nextest_args = parse_args(sys.argv[1:] if argv is None else argv)

    if args.list:
        for item in SELECTED_TESTS:
            print(f"[{item.category}] {item.package}::{item.binary} {item.name}")
        print(f"Total selected tests: {len(SELECTED_TESTS)}")
        return 0

    if not args.skip_self_test:
        print("==> Running anti-polling suite selector unit tests", file=sys.stderr)
        rc = run_self_tests()
        if rc != 0:
            return rc

    try:
        validate_environment(os.environ)
    except SuiteValidationError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    if args.check_env:
        print(
            f"Environment valid for {len(SELECTED_TESTS)} anti-polling tests.",
            file=sys.stderr,
        )
        return 0

    try:
        check_required_tools()
    except SuiteValidationError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    test_env = build_test_env(os.environ)
    filter_expr = build_filter_expression()
    target_args = nextest_target_args()

    if not args.skip_build_prereqs:
        prereq_cmd = prerequisite_build_command()
        print(
            f"==> Building prerequisite binaries: {' '.join(prereq_cmd)}",
            file=sys.stderr,
        )
        prereq = subprocess.run(prereq_cmd, cwd=CODEX_RS_DIR, env=test_env, check=False)
        if prereq.returncode != 0:
            return prereq.returncode

    list_cmd = [
        "cargo",
        "nextest",
        "list",
        "--message-format",
        "json",
        *target_args,
        "-E",
        filter_expr,
    ]
    print(
        f"==> Verifying exact nextest inventory ({len(SELECTED_TESTS)} tests)",
        file=sys.stderr,
    )
    listed = subprocess.run(
        list_cmd,
        cwd=CODEX_RS_DIR,
        env=test_env,
        stdout=subprocess.PIPE,
        stderr=None,
        text=True,
        check=False,
    )
    if listed.returncode != 0:
        return listed.returncode

    try:
        payload = json.loads(listed.stdout)
        matched = validate_inventory(payload)
    except (json.JSONDecodeError, SuiteValidationError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    print(
        f"==> Inventory verified: {len(matched)}/{len(SELECTED_TESTS)} tests matched",
        file=sys.stderr,
    )

    run_cmd = [
        "cargo",
        "nextest",
        "run",
        *target_args,
        "--no-fail-fast",
        "--no-tests=fail",
        "--retries",
        "0",
        "-E",
        filter_expr,
        *extra_nextest_args,
    ]
    print("==> Running quota-free anti-polling regression suite", file=sys.stderr)
    completed = subprocess.run(run_cmd, cwd=CODEX_RS_DIR, env=test_env, check=False)
    return completed.returncode


if __name__ == "__main__":
    raise SystemExit(main())
