from datetime import UTC, datetime
import gzip
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from estimate import MINUTE, build_report, simulate
from nenpi_contract.command_classification import classify_steps

NOW = 1_800_000_000_000


def row(kind, minute, payload, **fields):
    stamp = datetime.fromtimestamp((NOW + round(minute * MINUTE)) / 1000, UTC)
    return dict(type=kind, timestamp=stamp.isoformat(timespec="milliseconds"), payload=payload, **fields)


def event(kind, minute, **fields):
    return row("event_msg", minute, dict(type=kind, **fields))


def meta(owner="private-root", **fields):
    return row("session_meta", -60, dict(id=owner, cwd="/private/work", **fields))


def usage(minute, turn="turn-A", response=None, owner="private-root", tokens=5000, cached=4500):
    return row("token_usage_record", minute, dict(
        thread_id=owner, turn_id=turn, response_id=response or f"response-{minute}",
        model="private-model", usage=dict(input_tokens=tokens, cached_input_tokens=cached, output_tokens=20),
    ))


def call(minute, identifier, command="gh pr checks 14", *, code=False):
    fields = (dict(type="custom_tool_call", name="exec", input=command) if code else
              dict(type="function_call", name="exec_command", arguments=json.dumps(dict(cmd=command))))
    return row("response_item", minute, dict(call_id=identifier, **fields))


def result(minute, identifier, output="pending", *, code=False):
    kind = "custom_tool_call_output" if code else "function_call_output"
    return row("response_item", minute, dict(type=kind, call_id=identifier, output=output))


def delivery(minute, call_id="private-call", process_id="private-process", *, owner="private-root",
             kind="process", identifier="private-msg"):
    return row("response_item", minute, dict(
        type="message", role="user", content=[dict(
            type="input_text",
            text=f"<async_tool_completion>id={identifier} owner={owner} turn=turn-A call={call_id} "
                 f"kind={kind} process={process_id} cell=1 status=exited(0) truncated=0\n</async_tool_completion>",
        )],
    ))


def command_end(minute, seconds, call_id="private-call", process_id="private-process"):
    return event("exec_command_end", minute, turn_id="turn-A", call_id=call_id, process_id=process_id,
                 completed_at_ms=NOW + round(minute * MINUTE), duration=dict(secs=seconds, nanos=0))


def command_item(minute, seconds, call_id="private-call", process_id="private-process", *,
                 owner="private-root", turn="turn-A", source="unified_exec_startup", persisted=None):
    return event("item_completed", minute if persisted is None else persisted,
                 thread_id=owner, turn_id=turn, completed_at_ms=NOW + round(minute * MINUTE),
                 started_at_ms=NOW + round(minute * MINUTE) - seconds * 1000,
                 item=dict(type="CommandExecution", id=call_id, process_id=process_id, source=source,
                           status="completed", command=["example"], cwd="file:///example", parsed_cmd=[],
                           duration=dict(secs=seconds, nanos=0), exit_code=0))


def write(home, records, name="rollout-test.jsonl", archive=False):
    folder = home / ("archived_sessions" if archive else "sessions") / "2000"
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / name
    data = "".join(json.dumps(record) + "\n" for record in records)
    if name.endswith(".gz"):
        path.write_bytes(gzip.compress(data.encode()))
    else:
        path.write_text(data)
    os.utime(path, (1, 1))
    return path


class EstimateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)

    def report(self, *homes):
        return build_report(homes or [self.home], NOW, NOW + 30 * MINUTE)

    def test_pinned_nenpi_contract(self):
        fixture = json.loads((HERE / "command-classification.json").read_text())
        for case in fixture["cases"]:
            with self.subTest(case=case.get("id")):
                self.assertEqual(classify_steps(case["steps"], **(fixture["defaults"] | case.get("options", {}))),
                                 case["expect"])

    def test_counts_each_response_once_and_discards_foreign_and_replayed_steps(self):
        records = [meta(), event("task_started", -20, turn_id="turn-A")]
        for minute in (-4, -2, 1):
            records.extend([call(minute, f"call-{minute}"), usage(minute),
                            result(minute + 0.1, f"call-{minute}")])
        records.extend([
            call(2, "mixed-poll"),
            call(2, "mixed-edit", "git status"),
            usage(2),
            result(2.1, "mixed-poll"),
            result(2.1, "mixed-edit"),
            row("compacted", 3, {"replacement_history": [
                usage(1), delivery(2), call(2, "replayed-poll"),
            ]}),
            call(4, "new-group"),
            usage(4),
            result(4.1, "new-group"),
            usage(5, owner="foreign-private-owner"),
            event("task_complete", 6, turn_id="turn-A"),
            meta("ignored-second-meta"),
        ])
        copied_profile = self.home / "private-other-profile"
        write(copied_profile, records[:8])
        write(self.home, records, "rollout-cold-resume.jsonl.gz", archive=True)
        report = self.report(self.home, copied_profile)
        self.assertEqual(report["profile_homes"], 2)
        checks = report["by_owner"]["root"]["observed_checks"]
        self.assertEqual(checks["pure_poll_responses"], 1)
        self.assertEqual(checks["pure_poll_input_tokens"], 5000)
        self.assertEqual(checks["mixed_responses"], 1)
        self.assertEqual(checks["watch_responses"], 0)
        self.assertEqual(report["coverage"]["compressed_files_read"], 1)
        self.assertEqual(report["coverage"]["duplicate_thread_files_skipped"], 1)
        self.assertEqual(report["coverage"]["foreign_records_skipped"], 1)
        self.assertEqual(report["coverage"]["typed_usage_responses"], 3)
        self.assertNotIn("private-", json.dumps(report))

    def test_joins_owned_deliveries_preserves_unknown_coverage_and_unions_waits(self):
        write(self.home, [
            meta(), event("task_started", -2, turn_id="turn-A"), usage(-1),
            event("task_complete", 0, turn_id="turn-A"),
            command_end(13, 15 * 60),
            command_end(13, 9 * 60, "other", "other-process"),
            command_end(13, 6 * 60, "unmatched", ""),
            event("task_started", 13.001, turn_id="turn-B"),
            delivery(13.002),
            delivery(13.003),
            delivery(13.002, "other", "other-process", identifier="other-msg"),
            delivery(13.002, owner="foreign-owner"),
            delivery(13.002, kind="cell", identifier="private-cell"),
            usage(13.01, turn="turn-B"),
            event("task_complete", 14, turn_id="turn-B"),
        ])
        child = meta("private-child", parent_thread_id="private-root", subagent_history_start_ordinal=4)
        write(self.home, [child, dict(usage(1, owner="private-child"), ordinal=1),
                          dict(event("task_started", 2, turn_id="turn-A"), ordinal=4),
                          dict(usage(2.1, owner="private-child"), ordinal=5),
                          dict(usage(2.1, owner="private-child"), ordinal=5)], "rollout-child.jsonl")
        report = self.report()
        root = report["by_owner"]["root"]
        observed = root["observed_process_completion"]
        self.assertEqual(observed["process_deliveries"], 2)
        self.assertEqual(observed["commands_at_least_5m"], 3)
        self.assertEqual(observed["matched_commands_at_least_5m"], 2)
        self.assertEqual(observed["unmatched_commands_at_least_5m"], 1)
        self.assertEqual(root["observed_wake_timing"]["delivery_ms"],
                         {"count": 2, "median_ms": 120, "p95_ms": 120})
        cadence = root["hypothetical_cadence"]["all"]["5"]
        self.assertEqual(cadence["requests"], 2)
        self.assertEqual(cadence["waits"], 1)
        self.assertEqual(cadence["input_token_proxy"], 10_000)
        self.assertEqual(cadence["cached_input_token_proxy"], 9_000)
        coverage = report["coverage"]
        for field in ("cell_deliveries_excluded", "foreign_deliveries_skipped",
                      "duplicate_delivery_ids_skipped", "inherited_records_skipped",
                      "duplicate_ordinals_skipped", "child_threads_in_window"):
            self.assertEqual(coverage[field], 1, field)
        self.assertEqual(report["by_owner"]["child"]["observed_process_completion"]["process_deliveries"], 0)

    def test_cadence_is_strictly_before_end_and_removes_outliers(self):
        alternatives = simulate([(20 * MINUTE, 100, 80), (181 * MINUTE, None, None)])
        self.assertEqual(alternatives["all"]["5"]["requests"], 39)
        self.assertEqual(alternatives["all"]["5"]["requests_missing_input"], 36)
        self.assertEqual(alternatives["excluding_over_3h"]["5"]["requests"], 3)
        self.assertEqual(alternatives["periods_over_3h"], 1)

    def test_paginated_command_items_match_owner_turn_call_and_process(self):
        write(self.home, [
            meta(), event("task_started", -2, turn_id="turn-A"), usage(-1),
            event("task_complete", 0, turn_id="turn-A"),
            command_end(12.999, 9 * 60, "dual", "dual-process"),
            command_item(13, 9 * 60, "dual", "dual-process"),
            command_item(13, 15 * 60, persisted=13.003),
            command_item(13, 15 * 60, "foreign", "foreign-process", owner="another-owner"),
            command_item(13, 15 * 60, "wrong-turn", "different-process", turn="turn-Z"),
            command_item(13, 15 * 60, "interaction", "interaction-process", source="unified_exec_interaction"),
            event("task_started", 13.001, turn_id="turn-B"),
            delivery(13.002),
            delivery(13.002, "dual", "dual-process", identifier="dual-delivery"),
            delivery(13.002, "foreign", "foreign-process", identifier="foreign-delivery"),
            delivery(13.002, "wrong-turn", "different-process", identifier="different-turn-delivery"),
            delivery(13.002, "dual", "different-process", identifier="different-process-delivery"),
            usage(13.01, turn="turn-B"), event("task_complete", 14, turn_id="turn-B"),
        ])
        report = self.report()
        root = report["by_owner"]["root"]
        observed = root["observed_process_completion"]
        self.assertEqual(observed["process_deliveries"], 5)
        self.assertEqual(observed["deliveries_without_command_end"], 3)
        self.assertEqual(observed["commands_at_least_5m"], 3)
        self.assertEqual(observed["matched_commands_at_least_5m"], 2)
        self.assertEqual(observed["unmatched_commands_at_least_5m"], 1)
        self.assertEqual(root["observed_wake_timing"]["delivery_ms"],
                         {"count": 2, "median_ms": 120, "p95_ms": 120})
        self.assertEqual(root["hypothetical_cadence"]["all"]["5"]["requests"], 2)
        self.assertEqual(report["coverage"]["foreign_records_skipped"], 1)

    def test_applied_shake_and_hypothetical_potential_remain_separate(self):
        write(self.home, [meta(), event("task_started", 0, turn_id="turn-A"),
                          usage(1, tokens=6000, cached=5500),
                          row("compacted", 2, {"message": "[shake] context reduced surgically (automatic)",
                                              "replacement_history": [usage(1), delivery(1)]}),
                          usage(3, tokens=4000, cached=3000), usage(4, tokens=4400, cached=3500)])
        write(self.home, [meta("private-other"), event("task_started", 0, turn_id="turn-A"),
                          call(1, "large"), usage(1, owner="private-other", tokens=4000, cached=0),
                          result(2, "large", "sensitive-output" * 1000),
                          usage(3, owner="private-other", tokens=30000, cached=5000)], "rollout-potential.jsonl")
        report = self.report()["by_owner"]["root"]
        applied = report["applied_shake"]
        self.assertEqual(applied["markers_automatic"], 1)
        self.assertEqual(applied["observed_input_drop_tokens"], 2000)
        self.assertEqual(applied["extra_uncached_input_tokens"], 500)
        self.assertEqual(applied["equal_weight_payback_reached"], 1)
        self.assertEqual(report["potential_context_reduction"]["prompt_groups_with_candidate"], 1)
        self.assertEqual(report["observed_process_completion"]["process_deliveries"], 0)

    def test_legacy_and_code_mode_contribute_single_steps(self):
        checks = [meta(), event("task_started", 0, turn_id="turn-A")]
        script = 'await tools.write_stdin({session_id: 14, chars:""});'
        for minute in range(1, 4):
            checks.extend([call(minute, str(minute), script, code=True),
                           event("token_count", minute, info=dict(
                               total_token_usage=dict(input_tokens=minute * 200, output_tokens=minute),
                               last_token_usage=dict(input_tokens=200, cached_input_tokens=150, output_tokens=1))),
                           result(minute + 0.2, str(minute), "running", code=True)])
        write(self.home, checks)
        report = self.report()
        self.assertEqual(report["coverage"]["legacy_usage_responses"], 3)
        self.assertEqual(report["coverage"]["legacy_only_threads_in_window"], 1)
        self.assertEqual(report["by_owner"]["root"]["observed_checks"]["pure_poll_responses"], 1)

    def test_zstd_coverage_reflects_the_local_python_decoder(self):
        sessions = self.home / "sessions"
        sessions.mkdir()
        file = sessions / "rollout-zstd.jsonl.zst"
        try:
            from compression import zstd
        except ImportError:
            file.write_bytes(b"unknown zstd")
            self.assertEqual(self.report()["coverage"]["zstd_files_not_read"], 1)
        else:
            body = "\n".join(json.dumps(record) for record in [meta(), usage(1)]) + "\n"
            file.write_bytes(zstd.compress(body.encode()))
            self.assertEqual(self.report()["coverage"]["compressed_files_read"], 1)
            file.write_bytes(b"invalid zstd")
            self.assertEqual(self.report()["coverage"]["files_unreadable"], 1)

    def test_empty_json_is_share_safe_and_isolated_from_current_directory(self):
        (self.home / "argparse.py").write_text('raise RuntimeError("cwd import")\n')
        (self.home / "auth.json").write_text('{"key": "private-credential"}\n')
        env = os.environ | {"PYTHONPATH": str(self.home), "CODEX_HOME": str(self.home)}
        result = subprocess.run(
            [sys.executable, "-I", "-S", "-B", str(HERE / "estimate.py"), "--json"],
            cwd=self.home, env=env, check=True, capture_output=True, text=True,
        )
        report = json.loads(result.stdout)
        self.assertEqual(report["schema_version"], 1)
        self.assertEqual(report["coverage"]["profile_homes_missing_rollouts"], 1)
        self.assertNotIn(str(self.home), result.stdout)
        self.assertNotIn("private-credential", result.stdout)
        self.assertEqual({item.name for item in self.home.iterdir()}, {"argparse.py", "auth.json"})


if __name__ == "__main__":
    unittest.main()
