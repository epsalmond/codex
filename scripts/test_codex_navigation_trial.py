"""Focused tests for local session-trial accounting and publication."""

import datetime as dt
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
import uuid

from codex_navigation_trial_metrics import PREFIX, locked, publish, render
from codex_navigation_trial_observation import observe


def thread_id():
    return str(
        uuid.UUID(
            int=(int(time.time() * 1000) << 80)
            | (7 << 76)
            | (2 << 62)
            | (uuid.uuid4().int & ((1 << 62) - 1))
        )
    )


class ObservationTest(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.home = Path(self.scratch.name)
        self.root, self.child = thread_id(), thread_id()
        self.events = self.home / "events.jsonl"
        self.trace = self.home / "trace.log"
        self.now = time.time()
        self.write(
            self.events,
            [
                {"type": "thread.started", "thread_id": self.root},
                {"type": "turn.completed"},
            ],
        )

    def write(self, path, entries):
        path.write_text("".join(json.dumps(entry) + "\n" for entry in entries))

    def rollout(self, thread, total, extra_events=True):
        day = dt.datetime.fromtimestamp(self.now, dt.timezone.utc).strftime("%Y/%m/%d")
        folder = self.home / "sessions" / day
        folder.mkdir(parents=True, exist_ok=True)
        stamp = dt.datetime.fromtimestamp(self.now, dt.timezone.utc).isoformat()
        usage = {
            "input_tokens": total,
            "cached_input_tokens": 2,
            "cache_write_input_tokens": 1,
            "output_tokens": 4,
        }
        record = {
            "timestamp": stamp,
            "type": "token_usage_record",
            "payload": {
                "thread_id": thread,
                "session_id": self.root,
                "turn_id": "turn-1",
                "response_id": "response-1",
                "usage": usage,
            },
        }
        rows = [{"type": "session_meta", "payload": {"id": thread}}, record]
        if extra_events:
            rows.extend(
                [
                    record,
                    {
                        **record,
                        "payload": {**record["payload"], "thread_id": "copied-parent"},
                    },
                    {
                        **record,
                        "timestamp": "2000-01-01T00:00:00Z",
                        "payload": {
                            **record["payload"],
                            "response_id": "before-resume",
                        },
                    },
                    {
                        "timestamp": stamp,
                        "type": "event_msg",
                        "payload": {"type": "task_complete", "turn_id": "turn-1"},
                    },
                ]
            )
        self.write(folder / f"rollout-2026-11-30T10-11-12-{thread}.jsonl", rows)

    def traces(self, child=True):
        lines = []
        for thread, total in [(self.root, 13)] + ([(self.child, 23)] if child else []):
            lines.extend(
                [
                    f'event.name="codex.sse_event" event.kind=response.completed conversation.id={thread} '
                    f"input_token_count={total} cached_token_count=2 cache_write_token_count=1 output_token_count=4",
                    f'event.name="codex.turn_profile" conversation.id={thread} turn_id="turn-1" '
                    "sampling_request_count=1 sampling_retry_count=0",
                ]
            )
        if child:
            call = f'event.name="codex.tool_call_received" conversation.id={self.child} call_id="call-1" '
            call += 'tool_name="semantic_navigation" tool_namespace="functions" tool_source="code_mode"'
            lines.extend([call, call])
        self.trace.write_text(
            "".join(
                f"2026-11-30T10:11:12Z INFO codex_otel.trace_safe: {line}\n"
                for line in lines
            )
        )

    def observe_run(self):
        return observe(self.events, self.trace, self.home, self.now - 1, self.now + 1)

    def test_child_usage_dedup_cache_split_and_nested_call(self):
        self.rollout(self.root, 13)
        self.rollout(self.child, 23)
        self.traces()
        result = observe(self.events, self.trace, self.home, self.now - 1, self.now + 1)
        self.assertEqual(result["threads_observed"], 2)
        self.assertEqual(result["usage_coverage"], "complete")
        self.assertEqual(
            result["tokens"],
            {"fresh_input": 30, "cached_input": 4, "cache_write_input": 2, "output": 8},
        )
        self.assertEqual(result["navigation_calls"], {"direct": 0, "code_mode": 1})

    def test_missing_descendant_keeps_positive_evidence_and_marks_partial(self):
        self.rollout(self.root, 13)
        self.traces()
        result = observe(self.events, self.trace, self.home, self.now - 1, self.now + 1)
        self.assertEqual(result["usage_coverage"], "partial")
        self.assertEqual(result["navigation_use"], "used")

    def test_missing_terminal_evidence_never_counts_an_unused_run(self):
        self.rollout(self.root, 13, extra_events=False)
        self.traces(child=False)
        result = observe(self.events, self.trace, self.home, self.now - 1, self.now + 1)
        self.assertEqual(result["usage_coverage"], "partial")
        self.assertEqual(result["navigation_use"], "unknown")

    def test_missing_usage_with_matching_native_and_trace_rows_is_partial(self):
        self.rollout(self.root, 13)
        self.rollout(self.child, 23)
        for thread in (self.root, self.child):
            with self.subTest(thread=thread):
                self.traces()
                profile = (
                    f'conversation.id={thread} turn_id="turn-1" sampling_request_count='
                )
                self.trace.write_text(
                    self.trace.read_text().replace(profile + "1", profile + "2")
                )
                result = self.observe_run()
                self.assertEqual(result["usage_coverage"], "partial")
                self.assertEqual(result["tokens"]["fresh_input"], 30)
                self.assertEqual(result["navigation_use"], "used")

    def test_prewarm_event_neither_supplies_nor_replaces_usage(self):
        self.rollout(self.root, 13)
        self.traces(child=False)
        line, profile = self.trace.read_text().splitlines(keepends=True)
        warmup = (
            "2026-11-30T10:11:12Z INFO codex_otel.trace_safe: "
            f'event.name="codex.startup_phase" conversation.id={self.root} '
            'startup.phase="startup_prewarm_websocket_warmup"\n'
        )
        self.trace.write_text(warmup + line + profile)
        self.assertEqual(self.observe_run()["usage_coverage"], "complete")
        self.trace.write_text(warmup + line + line + profile)
        self.assertEqual(self.observe_run()["usage_coverage"], "partial")
        self.trace.write_text(
            warmup + line + line + profile.replace("request_count=1", "request_count=2")
        )
        result = self.observe_run()
        self.assertEqual(result["usage_coverage"], "partial")
        self.assertEqual(result["tokens"]["fresh_input"], 10)

    def test_missing_sampling_count_and_retries_mark_usage_partial(self):
        self.rollout(self.root, 13)
        self.traces(child=False)
        raw = self.trace.read_text()
        for field, replacement in (
            (" sampling_request_count=1", ""),
            ("sampling_retry_count=0", "sampling_retry_count=1"),
        ):
            with self.subTest(field=field):
                self.trace.write_text(raw.replace(field, replacement))
                self.assertEqual(self.observe_run()["usage_coverage"], "partial")

    def test_navigation_counts_only_native_functions_identity(self):
        self.rollout(self.root, 13)
        self.rollout(self.child, 23)
        self.traces()
        raw = self.trace.read_text()
        expected_counts = {"direct": 0, "code_mode": 0}
        for namespace, use in ((' tool_namespace="plugin"', "unused"), ("", "unknown")):
            with self.subTest(namespace=namespace):
                self.trace.write_text(
                    raw.replace(' tool_namespace="functions"', namespace)
                )
                result = self.observe_run()
                self.assertEqual(result["navigation_use"], use)
                self.assertEqual(result["navigation_calls"], expected_counts)


class MetricsTest(unittest.TestCase):
    def test_preseeded_cohorts_and_no_identifying_fields(self):
        trial = {
            "id": "private-id",
            "arm": "on",
            "cohort": "paired",
            "runs": [
                {
                    "phase": "start",
                    "status": "completed",
                    "elapsed_seconds": 25,
                    "navigation_use": "used",
                    "navigation_calls": {"code_mode": 1},
                    "grade": "correct",
                    "usage_coverage": "partial",
                    "tokens": {"fresh_input": 415},
                    "baseline": {"cwd": "/private/source"},
                },
            ],
        }
        text = render([trial], 50)
        key = 'arm="on",cohort="paired",phase="start"'
        self.assertIn(f"{PREFIX}runs_started_total{{{key}}} 1\n", text)
        self.assertIn(
            f'{PREFIX}runs_started_total{{arm="on",cohort="random",phase="start"}} 0\n',
            text,
        )
        self.assertIn(
            f'{PREFIX}navigation_calls_total{{{key},source="code_mode"}} 1\n', text
        )
        self.assertIn(f'{PREFIX}run_duration_seconds_bucket{{{key},le="30"}} 1\n', text)
        self.assertIn(f'{PREFIX}runs_quality_total{{{key},grade="correct"}} 1\n', text)
        self.assertIn(f'{PREFIX}tokens_total{{{key},kind="fresh_input"}} 0\n', text)
        for secret in ("private-id", "/private/source", "415"):
            self.assertNotIn(secret, text)

    def test_snapshot_accounts_for_abandoned_but_not_active_launch(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            trial = root / "trial"
            trial.mkdir()
            receipt = trial / "receipt.json"
            receipt.write_text(
                json.dumps(
                    {
                        "arm": "off",
                        "cohort": "random",
                        "runs": [{"phase": "start", "status": "running"}],
                    }
                )
            )
            target = root / "snap.prom"
            key = 'arm="off",cohort="random",phase="start",status="abandoned"'
            with locked(trial / "run.lock"):
                publish(root, target)
                self.assertIn(
                    f"{PREFIX}runs_terminal_total{{{key}}} 0\n", target.read_text()
                )
            publish(root, target)
            self.assertIn(
                f"{PREFIX}runs_terminal_total{{{key}}} 1\n", target.read_text()
            )
            self.assertEqual(
                json.loads(receipt.read_text())["runs"][0]["status"], "abandoned"
            )

    def test_cli_bootstraps_private_state_and_readable_snapshot(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            run = Path(__file__).with_name("codex-navigation-trial")
            state = root / "state"
            target = root / "trial.prom"
            subprocess.run(
                [run, "--state", state, "--metrics-file", target, "metrics"], check=True
            )
            self.assertEqual(os.stat(state).st_mode & 0o777, 0o700)
            self.assertEqual(os.stat(target).st_mode & 0o777, 0o644)
            self.assertIn(PREFIX + "snapshot_timestamp_seconds", target.read_text())


if __name__ == "__main__":
    unittest.main()
