# Quota-free anti-polling regression suite

Run the focused local-mock regression suite for event-driven completion,
automatic wake delivery, and polling guards with one command:

```sh
just test-no-polling
```

This command runs the selection-validator unit tests in
`scripts/test_test_no_polling.py`, verifies the host environment, builds
required local helper binaries, checks that `cargo nextest list` resolves the
exact expected test set with zero missing or ignored cases, and executes those
54 Rust integration tests with `--no-tests=fail`, `--no-fail-fast`, and
`--retries 0`.

## Quota-free guarantees

- Every Rust test in the suite talks only to an in-process loopback mock
  Responses/SSE server (`start_mock_server`, `start_streaming_sse_server`,
  `start_routed_streaming_sse_server`, or
  `create_mock_responses_server_sequence`) with an isolated temporary
  `CODEX_HOME`.
- `scripts/test_no_polling.py` scrubs `OPENAI_API_KEY`, `CODEX_API_KEY`,
  `CODEX_ACCESS_TOKEN`, `OPENAI_BASE_URL`, `OPENAI_ORG_ID`,
  `OPENAI_PROJECT_ID`, `OPENAI_FEDERATION_RULE_ID`,
  `OPENAI_IDENTITY_TOKEN_FILE`, `OPENAI_IDENTITY_TOKEN_SOURCE`,
  `OPENAI_SPIFFE_AUDIENCE`, `OPENAI_SPIFFE_ID`,
  `OPENAI_WORKLOAD_IDENTITY_CONTEXT`, and `CODEX_HOME` from the child test
  environment so host credentials and user configuration cannot leak into test
  runs.
- No live API credentials, paid endpoints, or real-model calls are used.

## Prerequisites and environment checks

- **Host OS**: Linux or macOS. Windows is rejected explicitly because selected
  POSIX fixtures (`nested_process_wake_tests` and `polling_tools_tests`) are
  unavailable or skipped on Windows.
- **Tools**: `just`, `python3` (3.10+), `cargo`, and `cargo-nextest`
  (`cargo install --locked cargo-nextest`).
- **Helper binaries**: `scripts/test_no_polling.py` builds
  `codex-code-mode-host` (and `codex-linux-sandbox` on Linux) before invoking
  nextest, and sets `RUST_MIN_STACK=16777216` (16 MiB) and
  `NEXTEST_PROFILE=local`.
- **No silent skips**: The runner fails fast if `CODEX_SANDBOX_NETWORK_DISABLED`,
  `CODEX_SANDBOX=seatbelt`, non-local `CODEX_TEST_ENVIRONMENT`, or
  `CODEX_TEST_REMOTE_ENV` is set, because those settings trigger `skip_if_*`
  early returns in the underlying integration tests.

### Helpful options

```sh
# Print the exact 54-test inventory without compiling or running
just test-no-polling --list

# Run only the Python validator unit tests and host environment checks
just test-no-polling --check-env

# Forward additional cargo-nextest arguments after --
just test-no-polling -- --status-level all
```

## Selected coverage

All 54 Rust integration tests live in `codex-core::all` (44 tests) and
`codex-app-server::all` (10 tests):

1. **Native process completion (`codex-core`)**:
   - `suite::unified_exec::async_process_completion_tests::native_completion_is_appended_in_the_active_turn_without_stdin::{success,nonzero}`
   - `suite::unified_exec::async_process_completion_tests::idle_tests::idle_owner_receives_native_completion::{v2_idle,v2_final_boundary,v2_pause_resume,v2_reject_compact_resume,intentional_close}`
   - Verifies bounded request counts, zero `write_stdin` calls in the scripted
     flow, exact `call=`/`owner=`/`process=`/`kind=process` receipt identity,
     and single delivery across idle wake, final-boundary delivery, pause/resume,
     rejected-turn compaction recovery, and close.
2. **Polling-tool and idle-delay guards (`codex-core`)**:
   - `suite::unified_exec::async_process_completion_tests::polling_tools_tests::*`
     (7 tests)
   - Covers empty `write_stdin` poll refusal under automatic completion,
     preserved non-empty stdin/TTY/in-cell `write_stdin` behavior, immediate
     refusal of idle shell `sleep` and standalone Code Mode JS timers in root
     and child wake mode while delivering real completions/reports, and
     opt-in polling-mode preservation.
3. **Native cell completion & owned child completion (`codex-core`)**:
   - `suite::async_cell_completion_tests::{idle_root_wakes_once_on_cell_completion,paused_root_holds_cell_completion_for_next_message,interrupt_publishes_cancelled_cell_completion_once}`
   - `suite::agent_wake::{wake_mode_root_sleeps_until_child_reports,wait_agent_mode_polls_while_child_runs}`
   - `suite::agent_wake::owned_completion_tests::*` (3 tests)
   - `suite::agent_wake::cell_completion_tests::*` (4 tests)
   - Covers root wake-mode single-request cost vs. `wait_agent` polling
     baseline, owned helper retention through eviction/interruption, and Code
     Mode cell completion routing through child assignments.
4. **Nested wake & composed wake chains (`codex-core`)**:
   - `suite::subagent_notifications::nested_process_wake_tests::nested_process_completion_wakes_grandchild_child_and_root_then_drains`
   - `suite::subagent_notifications::nested_wake_tests::{nested_wake_reloads_waiting_parent_after_grandchild_report,nested_wake_reports_final_child_result_to_root_once}`
   - `suite::subagent_notifications::exec_nested_wake_tests::exec_root_keeps_polling_while_thread_spawn_descendants_wake`
   - `suite::subagent_notifications::code_mode_wake_tests::wake_mode_code_mode_child_request_gets_exec_terminate_and_clock_but_hides_polling`
   - Covers full root -> child -> grandchild -> native process wake chains with
     exact per-owner request counts and `WorkObservation` drain, waiting-parent
     cold reload under capacity pressure, Exec-root polling with waking
     descendants, and Code Mode child tool exposure (`exec_terminate` and
     `curr_time` exposed; `wait`, `sleep`, and `wait_agent` hidden).
5. **Race, interruption, and suspension (`codex-core`)**:
   - `suite::unified_exec::async_process_completion_tests::idle_tests::*`
     (5 explicit-input vs. idle-wake reservation/bind/steer/takeover race tests)
   - `suite::agent_wake::{wake_mode_reports_after_final_answer_start_one_wake_turn::{one_report,two_near_simultaneous_reports},wake_mode_interrupt_holds_reports_until_next_user_message,wake_mode_steered_message_clears_pause,wake_mode_interrupt_at_wake_turn_start_keeps_report}`
   - `suite::abort_tasks::graceful_suspend_preserves_a_finishing_child_result::{result_arrives_during_suspend,result_wakes_idle_root,fence_wins_before_wake_registration}`
6. **App-server same-turn polling guard (`codex-app-server`)**:
   - `suite::v2::polling_guard::polling_guard_same_turn_without_goal::*`
     (9 cases: `direct_checks`, `nested_code_mode_checks`,
     `changed_target_continues`, `parallel_code_mode_continues`,
     `parallel_direct_continues`, `malformed_nested_resets`,
     `unsupported_code_mode_continues`, `unregistered_tool_resets`, and
     `real_process_checks`)
   - `suite::v2::polling_guard::polling_guard_preserves_input_queued_before_the_fourth_check`

## Limits

- **Harness/guard proof, not real-model compliance**: Scripted mock responses
  prove that the harness, wake lifecycle, tool surface, and polling guards
  behave deterministically. They do not measure whether a real model chooses
  not to poll in live usage.
- **Scripted absence of `write_stdin`**: Asserting zero `write_stdin` calls in
  a scripted native completion flow verifies that the harness completes and
  delivers the result without polling; it does not establish tool absence in
  all configurations.
- **Scoped tool-exposure checks**: `code_mode_wake_tests` checks specific
  tools (`exec_terminate`, `curr_time`, and the absence of `wait`, `sleep`,
  and `wait_agent`) on a wake-mode Code Mode child, rather than every status
  tool across every role.
- **Close/pause request-count timing**: `idle_tests::intentional_close` and
  `idle_tests::v2_pause_resume` check request counts right after release/close
  rather than waiting out an extended settle window; delayed-wakeup exclusion
  is asserted by the `agent_wake` tests that wait through `SETTLE` and the
  deterministic hold-point race tests.
- **No packaged-binary smoke**: Packaged release binary verification lives
  separately in `scripts/smoke_codex_package.py`.
