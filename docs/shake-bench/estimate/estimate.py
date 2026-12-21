"""Read local Codex rollouts and report versioned aggregates without executing transcript content."""

import argparse
import sys

if sys.version_info < (3, 11):
    sys.exit("estimate requires Python 3.11 or newer")

from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict, deque
from itertools import chain
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime, timedelta
import gzip
import json
import math
import os
from pathlib import Path
import re
from statistics import median
import zlib

# With Python -I the script directory is intentionally absent from sys.path.
# Import only our packaged, pinned normalization contract from this directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from nenpi_contract.activity_model import exec_operations, unknown_tool_step
from nenpi_contract.command_classification import (
    Step,
    THRESHOLD,
    WINDOW_STEPS,
    _judge,
    merge_steps,
    result_key,
    tool_step,
)

CADENCES = (1, 5, 10, 60)
MINUTE = 60_000
LONG = 5 * MINUTE
OUTLIER = 180 * MINUTE
PROTECT_TOKENS = 16_000
STUB_TOKENS = 120
MIN_OUTPUT_TOKENS = 512
CALLS = {"custom_tool_call", "function_call", "local_shell_call"}
OUTPUTS = {f"{call}_output" for call in CALLS}
OTHER_MODEL_WORK = {
    "agent_message",
    "tool_search_call",
    "web_search_call",
    "image_generation_call",
}
SHAKE_MARKERS = {
    " (automatic, cold resume)": "automatic_cold_resume",
    " (automatic, escalated)": "automatic_escalated",
    " (automatic)": "automatic",
    "": "manual",
}
SHAKE_PREFIX = "[shake] context reduced surgically"


def timestamp(value):
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        return round(parsed.timestamp() * 1000) if parsed.tzinfo is not None else None
    except (ValueError, OverflowError, OSError):
        return None


def integer(value):
    return value if type(value) is int and value >= 0 else None


def object_fields(value):
    return value if isinstance(value, dict) else {}


@dataclass
class Usage:
    time: int
    turn: str
    tokens: int
    cached: int | None
    output: int | None
    typed: bool
    model: str | None
    group: int
    steps: dict
    mixed: bool


@dataclass
class Thread:
    owner: str
    role: str
    turns: dict = field(default_factory=dict)
    commands: dict = field(default_factory=dict)
    deliveries: dict = field(default_factory=dict)
    cells: dict = field(default_factory=dict)
    results: dict = field(default_factory=dict)
    result_tokens: dict = field(default_factory=dict)
    user_inputs: list = field(default_factory=list)
    shakes: list = field(default_factory=list)
    usage: dict = field(default_factory=dict)
    latest: int = 0
    legacy: bool = False


@contextmanager
def open_trace(path):
    if path.suffix == ".gz":
        with gzip.open(path, "rt", encoding="utf-8") as source:
            yield source
    elif path.suffix == ".zst":
        try:
            from compression import zstd
        except ImportError as error:
            raise UnsupportedCompression from error
        try:
            with zstd.open(path, "rt", encoding="utf-8") as source:
                yield source
        except zstd.ZstdError as error:
            raise OSError("invalid zstd rollout") from error
    else:
        with path.open(encoding="utf-8") as source:
            yield source


class UnsupportedCompression(Exception):
    pass


def parse_command_step(payload, cwd):
    name = payload.get("name", "local_shell_call")
    if not isinstance(name, str):
        return Step(), True
    try:
        if payload.get("type") == "local_shell_call":
            action = object_fields(payload.get("action"))
            nested = object_fields(action.get("exec"))
            return tool_step("local_shell_call", nested or action, cwd), False
        if payload.get("type") == "custom_tool_call" and name.split(".")[-1] == "exec":
            ops = exec_operations(payload.get("input"))
            return merge_steps([operation.step for operation in ops]), len(ops) > 1
        values = payload.get("arguments", payload.get("input", payload.get("action")))
        if isinstance(values, str):
            values = json.loads(values)
        if isinstance(values, dict) and all(
            values.get(key) is None or isinstance(values[key], str)
            for key in ("cwd", "workdir")
        ):
            return tool_step(name, values, cwd), False
    except (ValueError, TypeError, RecursionError, OverflowError):
        pass
    return unknown_tool_step(name), True


def response_text(payload):
    content = payload.get("content")
    if isinstance(content, list):
        for block in content:
            text = object_fields(block).get("text")
            if isinstance(text, str):
                yield text


def usage_sample(payload, moment, turn, group, steps, mixed, *, typed):
    tokens = integer(payload.get("input_tokens"))
    if tokens is None:
        return None
    cached = integer(payload.get("cached_input_tokens"))
    if cached is not None and cached > tokens:
        cached = None
    return Usage(
        moment,
        turn,
        tokens,
        cached,
        integer(payload.get("output_tokens")),
        typed,
        None,
        group,
        steps,
        mixed,
    )


def record_command(commands, turn, call, command, completed_at, coverage):
    if command.get("source") in ("user_shell", "unified_exec_interaction"):
        return
    process = command.get("process_id")
    duration = object_fields(command.get("duration"))
    end = integer(completed_at)
    seconds = integer(duration.get("secs"))
    nanos = integer(duration.get("nanos"))
    if not (
        isinstance(turn, str)
        and turn
        and isinstance(call, str)
        and call
        and end
        and seconds is not None
        and nanos is not None
        and nanos < 1_000_000_000
    ):
        coverage["command_ends_missing_join_fields"] += 1
        return
    start = end - seconds * 1000 - nanos // 1_000_000
    if start >= 0:
        key = (turn, call, process if isinstance(process, str) else "")
        commands.setdefault(key, (start, end))


def user_event(item, canonical, payload, turn, owner, moment):
    if item == "user_message":
        return moment, turn, payload.get("message"), payload.get("client_id"), None
    if canonical.get("type") == "UserMessage" and payload.get("thread_id") == owner:
        content = canonical.get("content")
        text = "".join(
            part["text"]
            for part in map(object_fields, content if isinstance(content, list) else [])
            if part.get("type") == "text" and isinstance(part.get("text"), str)
        )
        return (
            integer(payload.get("completed_at_ms")) or moment,
            payload.get("turn_id"),
            text,
            canonical.get("client_id"),
            canonical.get("id"),
        )
    return None


def read_transcript(source, coverage):
    thread = None
    cwd = ""
    turn = ""
    steps = {}
    saw_output = False
    mixed = False
    group = 0
    minimum_ordinal = None
    legacy = {}
    legacy_commands = {}
    legacy_total = None
    ordinals = set()
    user_ids = set()
    last_user = None
    for raw in source:
        try:
            record = object_fields(json.loads(raw))
        except (ValueError, RecursionError):
            coverage["malformed_lines"] += 1
            continue
        moment = timestamp(record.get("timestamp"))
        payload = object_fields(record.get("payload"))
        kind, item = record.get("type"), payload.get("type")
        if kind == "session_meta" and thread is None:
            owner = payload.get("id")
            if not isinstance(owner, str) or not owner:
                return None
            source_kind = payload.get("source")
            role = (
                "child"
                if payload.get("parent_thread_id")
                or "subagent" in object_fields(source_kind)
                else "root"
            )
            thread = Thread(owner, role)
            cwd = payload.get("cwd") if isinstance(payload.get("cwd"), str) else ""
            minimum_ordinal = integer(payload.get("subagent_history_start_ordinal"))
            continue
        if thread is None or moment is None or kind == "session_meta":
            continue
        ordinal = integer(record.get("ordinal"))
        if minimum_ordinal is not None and (
            ordinal is None or ordinal < minimum_ordinal
        ):
            coverage["inherited_records_skipped"] += 1
            continue
        if ordinal is not None:
            if ordinal in ordinals:
                coverage["duplicate_ordinals_skipped"] += 1
                continue
            ordinals.add(ordinal)
        owner = payload.get("thread_id", thread.owner)
        if owner != thread.owner:
            coverage["foreign_records_skipped"] += 1
            continue
        thread.latest = max(moment, thread.latest)
        if kind == "compacted":
            # Replacement history can contain old deliveries, tools and usage.
            message = payload.get("message")
            if isinstance(message, str) and message.startswith(SHAKE_PREFIX):
                suffix = message.split("\n", 1)[0].removeprefix(SHAKE_PREFIX)
                if suffix in SHAKE_MARKERS:
                    thread.shakes.append((moment, group, SHAKE_MARKERS[suffix]))
            group, steps, saw_output, mixed = group + 1, {}, False, False
            last_user = None
            continue
        if kind == "event_msg":
            turn_id = payload.get("turn_id")
            canonical = (
                object_fields(payload.get("item")) if item == "item_completed" else {}
            )
            if item in ("task_started", "turn_started") and isinstance(turn_id, str):
                turn = turn_id
                thread.turns.setdefault(turn, [moment, None])
                steps, saw_output, mixed = {}, False, False
                last_user = None
            elif item in (
                "task_complete",
                "turn_complete",
                "turn_aborted",
            ) and isinstance(turn_id, str):
                interval = thread.turns.get(turn_id)
                if interval is not None and interval[1] is None:
                    interval[1] = moment
                if turn_id == turn:
                    turn, steps, saw_output, mixed = "", {}, False, False
                    last_user = None
            elif user := user_event(
                item, canonical, payload, turn, thread.owner, moment
            ):
                when, user_turn, text, client_id, item_id = user
                identities = {
                    (kind, value)
                    for kind, value in (("client", client_id), ("item", item_id))
                    if isinstance(value, str) and value
                }
                previous_format = (
                    "item_completed" if item == "user_message" else "user_message"
                )
                # Older copies may carry both representations with no client ID.
                # Pair consecutive equivalent inputs within a turn.
                if last_user == (previous_format, user_turn, text):
                    thread.user_inputs[-1] = min(thread.user_inputs[-1], when)
                    last_user = None
                elif not user_ids.intersection(identities):
                    thread.user_inputs.append(when)
                    group += 1
                    coverage["unmatched_tool_batches"] += bool(steps)
                    steps, saw_output, mixed = {}, False, False
                    last_user = (item, user_turn, text)
                user_ids.update(identities)
            elif item == "token_count":
                info = object_fields(payload.get("info"))
                total = object_fields(info.get("total_token_usage"))
                counters = tuple(
                    integer(total.get(key)) for key in ("input_tokens", "output_tokens")
                )
                if turn and info and None not in counters and counters != legacy_total:
                    candidate = usage_sample(
                        object_fields(info.get("last_token_usage")),
                        moment,
                        turn,
                        group,
                        steps,
                        mixed,
                        typed=False,
                    )
                    if candidate is not None and (steps or mixed):
                        legacy[(ordinal, moment, len(legacy))] = candidate
                        steps, saw_output, mixed = {}, False, False
                        last_user = None
                if None not in counters:
                    legacy_total = counters
            elif item == "exec_command_end":
                record_command(
                    legacy_commands,
                    turn_id,
                    payload.get("call_id"),
                    payload,
                    payload.get("completed_at_ms"),
                    coverage,
                )
            elif (
                canonical.get("type") == "CommandExecution"
                and payload.get("thread_id") == thread.owner
            ):
                record_command(
                    thread.commands,
                    turn_id,
                    canonical.get("id"),
                    canonical,
                    payload.get("completed_at_ms"),
                    coverage,
                )
            continue
        if kind == "turn_context":
            coverage["unmatched_tool_batches"] += bool(steps)
            steps, saw_output, mixed = {}, False, False
            continue
        if kind == "token_usage_record":
            response = payload.get("response_id")
            usage_turn = payload.get("turn_id")
            if isinstance(response, str) and response and isinstance(usage_turn, str):
                sample = usage_sample(
                    object_fields(payload.get("usage")),
                    moment,
                    usage_turn,
                    group,
                    steps if usage_turn == turn else {},
                    mixed if usage_turn == turn else False,
                    typed=True,
                )
                if sample is not None:
                    model = payload.get("model")
                    sample.model = model if isinstance(model, str) and model else None
                    thread.usage.setdefault(response, sample)
            if usage_turn == turn:
                steps, saw_output, mixed = {}, False, False
                last_user = None
            continue
        if kind != "response_item":
            continue
        call_id = payload.get("call_id") or payload.get("id")
        if isinstance(item, str) and item in CALLS and isinstance(call_id, str):
            if saw_output:
                # A prior tool response without recorded usage is ambiguous.
                coverage["unmatched_tool_batches"] += bool(steps)
                steps, saw_output, mixed = {}, False, False
            step, is_mixed = parse_command_step(payload, cwd)
            steps.setdefault(call_id, step)
            mixed |= is_mixed
            last_user = None
        elif isinstance(item, str) and item in OUTPUTS and isinstance(call_id, str):
            output = payload.get("output")
            try:
                thread.results.setdefault(call_id, result_key(output))
                # Rough size for the hypothetical context policy only.
                size = (
                    len(output)
                    if isinstance(output, str)
                    else len(json.dumps(output, ensure_ascii=False))
                )
                thread.result_tokens.setdefault(call_id, (moment, (size + 3) // 4))
            except (ValueError, TypeError, RecursionError, OverflowError):
                coverage["unreadable_tool_results"] += 1
            saw_output = bool(steps)
        elif isinstance(item, str) and item in OTHER_MODEL_WORK:
            mixed = True
            last_user = None
        elif item == "message":
            role = payload.get("role")
            for text in response_text(payload):
                if role == "assistant" and text.strip():
                    mixed = True
                    last_user = None
                if role == "user" and text.startswith("<async_tool_completion>"):
                    parse_delivery(thread, text, moment, turn, coverage)
    if thread is not None:
        if legacy_commands:
            # Paginated rollouts use ItemCompleted. A legacy event with the same
            # identity represents the same command, regardless of record order.
            thread.commands = legacy_commands | thread.commands
        if not thread.usage and legacy:
            thread.legacy = True
            thread.usage = legacy
    return thread


def parse_delivery(thread, text, moment, turn, coverage):
    line = text.removeprefix("<async_tool_completion>").split("\n", 1)[0]
    metadata = dict(word.split("=", 1) for word in line.split() if "=" in word)
    if metadata.get("owner") != thread.owner:
        coverage["foreign_deliveries_skipped"] += 1
        return
    identifier = metadata.get("id")
    if metadata.get("kind") == "cell" and identifier:
        thread.cells.setdefault(identifier, moment)
        return
    key = tuple(metadata.get(name) for name in ("turn", "call", "process"))
    if metadata.get("kind") != "process" or not identifier or not all(key):
        coverage["unknown_delivery_format"] += 1
        return
    if identifier in thread.deliveries:
        coverage["duplicate_delivery_ids_skipped"] += 1
        return
    thread.deliveries[identifier] = (key, moment, turn)


def merged_ranges(intervals):
    ranges = []
    for start, end in sorted(intervals):
        if start >= end:
            continue
        if ranges and start <= ranges[-1][1]:
            ranges[-1] = (ranges[-1][0], max(end, ranges[-1][1]))
        else:
            ranges.append((start, end))
    return ranges


def overlaps(left, right):
    i, j = 0, 0
    while i < len(left) and j < len(right):
        start, end = max(left[i][0], right[j][0]), min(left[i][1], right[j][1])
        if start < end:
            yield start, end
        if left[i][1] <= right[j][1]:
            i += 1
        else:
            j += 1


def records_for_roots(roots, coverage, start):
    chosen = {}
    ranks = {}
    for root in roots:
        paths = sorted(root.rglob("rollout-*.jsonl*"))
        for path in paths:
            if not path.name.endswith((".jsonl", ".jsonl.gz", ".jsonl.zst")):
                continue
            if path.is_symlink() or not path.is_file():
                coverage["non_regular_files_skipped"] += 1
                continue
            coverage["files_considered"] += 1
            try:
                with open_trace(path) as source:
                    thread = read_transcript(source, coverage)
            except UnsupportedCompression:
                coverage["zstd_files_not_read"] += 1
                continue
            except (OSError, UnicodeError, EOFError, zlib.error):
                coverage["files_unreadable"] += 1
                continue
            if thread is None:
                coverage["missing_first_session_metadata"] += 1
                continue
            coverage["files_read"] += 1
            if path.suffix in (".gz", ".zst"):
                coverage["compressed_files_read"] += 1
            current = ranks.get(thread.owner)
            if current is not None:
                coverage["duplicate_thread_files_skipped"] += 1
            # Copies can be point-in-time snapshots. Keep the newest event stream,
            # with a more complete typed usage set winning ties. Avoid merging replays.
            rank = (thread.latest, not thread.legacy, len(thread.usage))
            if current is None or rank > current:
                ranks[thread.owner] = rank
                if thread.latest >= start:
                    chosen[thread.owner] = thread
    return chosen.values()


def batch_history(steps):
    """Keep at most one occurrence per signature and recipe target in a response."""
    signatures = {}
    recipes = set()
    history = []
    for step in steps:
        if step.signature:
            original = signatures.setdefault(step.signature, len(history))
            if original < len(history):
                if history[original].result != step.result:
                    history[original] = replace(history[original], result=None)
                step = replace(step, signature="")
        if step.family:
            target = (step.family, step.source)
            if target in recipes:
                step = replace(step, family="", source="")
            recipes.add(target)
        history.append(step)
    return history


def measure_checks(thread, usage, start, end, rows):
    groups = defaultdict(lambda: deque(maxlen=WINDOW_STEPS))
    for sample in usage:
        if not sample.steps:
            continue
        recent = groups[sample.group]
        batch = [
            replace(step, result=thread.results.get(call_id))
            for call_id, step in sample.steps.items()
        ]
        if any(step.write for step in batch):
            recent.clear()
            continue
        verdicts = [_judge(step, recent, THRESHOLD) for step in batch]
        recent.extend(batch_history(batch))
        if not start <= sample.time < end:
            continue
        checks = [verdict.kind for verdict in verdicts if verdict.polling]
        if not checks:
            if any(verdict.recipe_id for verdict in verdicts):
                rows["recipe_only_responses"] += 1
            continue
        if sample.mixed or len(checks) < len(verdicts) or len(set(checks)) > 1:
            category = "mixed"
        else:
            category = checks[0]
        rows[category + "_responses"] += 1
        rows[category + "_input_tokens"] += sample.tokens
        if sample.cached is None:
            rows[category + "_unknown_cache_responses"] += 1
        else:
            rows[category + "_cached_input_tokens"] += sample.cached


def first_after(times, moment):
    index = bisect_left(times, moment)
    return times[index] if index < len(times) else None


def measure_waits(thread, usage, start, end, observed, waits, timing):
    commands = thread.commands
    candidates = {
        key
        for key, (begin, finish) in commands.items()
        if start <= finish < end and finish - begin >= LONG
    }
    observed["commands_at_least_5m"] += len(candidates)
    matched = {}
    for key, delivered, _ in sorted(
        thread.deliveries.values(), key=lambda item: item[1]
    ):
        recorded = commands.get(key)
        if recorded is not None and recorded[1] <= delivered < end:
            matched.setdefault(key, delivered)
        if start <= delivered < end:
            observed["process_deliveries"] += 1
            if recorded is None or recorded[1] > delivered:
                observed["deliveries_without_command_end"] += 1
    observed["matched_commands_at_least_5m"] += len(candidates.intersection(matched))
    observed["unmatched_commands_at_least_5m"] += len(candidates.difference(matched))
    busy = merged_ranges(
        (begin, finish if finish is not None else max(begin, end))
        for begin, finish in thread.turns.values()
    )
    if not busy:
        return
    starts = sorted(interval[0] for interval in thread.turns.values())
    users = sorted(thread.user_inputs)
    usage_times = [sample.time for sample in usage]
    by_turn = defaultdict(list)
    for sample in usage:
        by_turn[sample.turn].append(sample.time)
    completed = sorted(
        finish for _, finish in thread.turns.values() if finish is not None
    )
    idle = [(previous[1], following[0]) for previous, following in zip(busy, busy[1:])]
    if completed and busy[-1][1] < end:
        idle.append((busy[-1][1], end))
    idle_begins = [begin for begin, _ in idle]
    for key in candidates.intersection(matched):
        _, finish = commands[key]
        index = bisect_right(idle_begins, finish) - 1
        if index < 0 or finish > idle[index][1] or finish - idle[index][0] < LONG:
            continue
        delivered = matched[key]
        following = first_after(starts, finish)
        user_input = first_after(users, finish)
        if (
            following is None
            or following > delivered
            or (user_input is not None and user_input <= delivered)
        ):
            observed["long_idle_without_supported_wake"] += 1
            continue
        # Require the recorded result to belong to the following turn's interval.
        turns = [
            turn_id
            for turn_id, interval in thread.turns.items()
            if interval[0] == following
            and (interval[1] is None or interval[1] >= delivered)
        ]
        if len(turns) != 1:
            observed["long_idle_without_supported_wake"] += 1
            continue
        timing["next_turn_ms"].append(following - finish)
        timing["delivery_ms"].append(delivered - finish)
        sampled = first_after(by_turn[turns[0]], delivered)
        if sampled is not None and (user_input is None or user_input > sampled):
            timing["next_usage_ms"].append(sampled - finish)
    live = merged_ranges(
        (max(begin, start), finish)
        for key, (begin, finish) in commands.items()
        if key in matched and start <= finish < end
    )
    for begin, finish in overlaps(live, idle):
        previous = bisect_right(usage_times, begin) - 1
        proxy = usage[previous] if previous >= 0 else None
        waits.append(
            (
                finish - begin,
                proxy.tokens if proxy is not None else None,
                proxy.cached if proxy is not None else None,
            )
        )


def simulate(waits):
    result = {}
    for label, selected in (
        ("all", waits),
        ("excluding_over_3h", [wait for wait in waits if wait[0] <= OUTLIER]),
    ):
        rows = {}
        for minutes in CADENCES:
            requests = tokens = cached = unknown_input = unknown_cache = periods = 0
            for elapsed, proxy, cached_proxy in selected:
                scheduled = (elapsed - 1) // (minutes * MINUTE)
                periods += bool(scheduled)
                requests += scheduled
                if proxy is None:
                    unknown_input += scheduled
                else:
                    tokens += scheduled * proxy
                if cached_proxy is None:
                    unknown_cache += scheduled
                else:
                    cached += scheduled * cached_proxy
            rows[str(minutes)] = dict(
                requests=requests,
                waits=periods,
                input_token_proxy=tokens,
                cached_input_token_proxy=cached,
                requests_missing_input=unknown_input,
                requests_missing_cache=unknown_cache,
            )
        result[label] = rows
    result["periods_over_3h"] = sum(wait[0] > OUTLIER for wait in waits)
    return result


def measure_shake(thread, usage, start, end, observed):
    times = [sample.time for sample in usage]
    users = sorted(thread.user_inputs)
    shakes = sorted(set(thread.shakes))
    for index, (moment, _, kind) in enumerate(shakes):
        if not start <= moment < end:
            continue
        observed["markers_" + kind] += 1
        before_index = bisect_left(times, moment) - 1
        after_index = bisect_right(times, moment)
        if before_index < 0 or after_index >= len(usage):
            observed["unpaired"] += 1
            continue
        before, after = usage[before_index], usage[after_index]
        previous_shake = shakes[index - 1][0] if index else -1
        next_shake = shakes[index + 1][0] if index + 1 < len(shakes) else end
        next_user = first_after(users, before.time + 1)
        if (
            before.time <= previous_shake
            or after.time >= min(end, next_shake)
            or (next_user is not None and next_user <= after.time)
            or not before.model
            or before.model != after.model
            or not before.typed
            or not after.typed
            or after.group != before.group + 1
        ):
            observed["ambiguous_pair"] += 1
            continue
        observed["comparable_pairs"] += 1
        reduction = before.tokens - after.tokens
        if reduction <= 0:
            observed["pairs_without_reduction"] += 1
            continue
        observed["pairs_with_reduction"] += 1
        observed["observed_input_drop_tokens"] += reduction
        if before.cached is None or after.cached is None:
            observed["pairs_missing_cache"] += 1
            continue
        extra = (
            0
            if kind == "automatic_cold_resume"
            else max(0, after.tokens - after.cached - (before.tokens - before.cached))
        )
        calls = 0
        for later in usage[after_index:]:
            if later.time >= min(
                end, next_shake, next_user if next_user is not None else end
            ):
                break
            if later.group != after.group or later.model != after.model:
                break
            calls += 1
        observed["pairs_with_read_count_proxy"] += 1
        observed["extra_uncached_input_tokens"] += extra
        observed["post_shake_calls"] += calls
        observed["equal_weight_payback_reached"] += calls >= max(
            1, math.ceil(extra / reduction)
        )


def measure_potential(thread, usage, start, end, potential):
    """One candidate per thread and prompt, using only uninterrupted growth."""
    excluded = {group + offset for _, group, _ in thread.shakes for offset in (0, 1)}
    groups = defaultdict(list)
    for sample in usage:
        if sample.typed and sample.group not in excluded:
            groups[sample.group].append(sample)
    for series in groups.values():
        pending = deque()
        eligible = 0
        previous = None
        best = 0
        for sample in series:
            if previous is not None and (
                sample.model != previous.model or sample.tokens < previous.tokens
            ):
                pending.clear()
                eligible = 0
            while (
                pending
                and pending[0][0] < sample.time
                and sample.tokens - pending[0][1] >= PROTECT_TOKENS
            ):
                _, _, amount = pending.popleft()
                eligible += amount
            if start <= sample.time < end:
                best = max(best, min(eligible, max(0, sample.tokens - PROTECT_TOKENS)))
            results = sorted(
                thread.result_tokens[call_id]
                for call_id in sample.steps
                if call_id in thread.result_tokens
            )
            if results and sample.output is not None:
                result_end = (
                    sample.tokens + sample.output + sum(size for _, size in results)
                )
                # Establish age only once the entire result batch has arrived.
                amount = sum(
                    size - STUB_TOKENS
                    for _, size in results
                    if size >= MIN_OUTPUT_TOKENS
                )
                if amount > 0:
                    pending.append((results[-1][0], result_end, amount))
            previous = sample
        if best:
            potential["prompt_groups_with_candidate"] += 1
            potential["largest_candidate_input_drop_tokens"] = max(
                potential["largest_candidate_input_drop_tokens"], best
            )


def latency(values):
    if not values:
        return dict(count=0, median_ms=None, p95_ms=None)
    values = sorted(values)
    return dict(
        count=len(values),
        median_ms=median(values),
        p95_ms=values[math.ceil(0.95 * len(values)) - 1],
    )


COVERAGE_FIELDS = (
    "profile_homes_missing_rollouts",
    "files_considered",
    "files_read",
    "compressed_files_read",
    "zstd_files_not_read",
    "files_unreadable",
    "non_regular_files_skipped",
    "missing_first_session_metadata",
    "duplicate_thread_files_skipped",
    "malformed_lines",
    "foreign_records_skipped",
    "foreign_deliveries_skipped",
    "inherited_records_skipped",
    "duplicate_ordinals_skipped",
    "duplicate_delivery_ids_skipped",
    "cell_deliveries_excluded",
    "unknown_delivery_format",
    "command_ends_missing_join_fields",
    "unmatched_tool_batches",
    "unreadable_tool_results",
    "root_threads_in_window",
    "child_threads_in_window",
    "threads_without_attributable_usage",
    "legacy_only_threads_in_window",
    "typed_usage_responses",
    "legacy_usage_responses",
)
CHECK_FIELDS = tuple(
    kind + "_" + field
    for kind in ("pure_poll", "watch", "mixed")
    for field in (
        "responses",
        "input_tokens",
        "cached_input_tokens",
        "unknown_cache_responses",
    )
)
DELIVERY_FIELDS = (
    "process_deliveries",
    "deliveries_without_command_end",
    "commands_at_least_5m",
    "matched_commands_at_least_5m",
    "unmatched_commands_at_least_5m",
    "long_idle_without_supported_wake",
)
SHAKE_FIELDS = (
    "unpaired",
    "ambiguous_pair",
    "comparable_pairs",
    "pairs_without_reduction",
    "pairs_with_reduction",
    "observed_input_drop_tokens",
    "pairs_missing_cache",
    "pairs_with_read_count_proxy",
    "extra_uncached_input_tokens",
    "post_shake_calls",
    "equal_weight_payback_reached",
)
ASSUMPTIONS = (
    "Repeated-check flags use Nenpi's signatures, a threshold of 3 distinct responses and a lookback of 30 normalized tool calls per owner and prompt group. Mixed flags include responses with other work. Repeated reads can be legitimate.",
    "Process delivery counts exclude Code Mode cell messages. Coverage counts unique cell deliveries in the window. Wake timing requires an owned command end, five minutes immediately between turns, and a following turn without a user message.",
    "Cadence alternatives use only matched commands finishing in the window. They union overlaps per owner and count checks strictly before each idle wait ends. Prior input includes cached tokens.",
    "Applied Shake pairs use adjacent recorded inputs in the same prompt and model. The illustrative payback compares one extra uncached token with one avoided input token, and assumes cold-resume cache expiry.",
    "Potential context reduction estimates output size at four characters per token and protects 16,000 recent tokens. Outputs below 512 tokens are ignored. Eligible outputs become 120-token placeholders.",
    "The report does not estimate quota, money, first-token latency or time saved. The sections overlap and should be read individually.",
)


def zeroes(fields):
    return Counter({field: 0 for field in fields})


def iso_time(moment):
    return datetime.fromtimestamp(moment / 1000, UTC).isoformat(timespec="seconds")


def build_report(homes, start, end):
    coverage = zeroes(COVERAGE_FIELDS)
    roots = []
    for home in homes:
        profile_roots = [
            root
            for name in ("sessions", "archived_sessions")
            if (root := home / name).is_dir()
        ]
        roots.extend(profile_roots)
        if not profile_roots:
            coverage["profile_homes_missing_rollouts"] += 1
    sections = {}
    for role in ("root", "child"):
        sections[role] = (
            zeroes((*CHECK_FIELDS, "recipe_only_responses")),
            zeroes(DELIVERY_FIELDS),
            [],
            defaultdict(list),
            zeroes(
                (*SHAKE_FIELDS, *("markers_" + kind for kind in SHAKE_MARKERS.values()))
            ),
            zeroes(
                ("prompt_groups_with_candidate", "largest_candidate_input_drop_tokens")
            ),
        )
    for thread in records_for_roots(roots, coverage, start):
        coverage["cell_deliveries_excluded"] += sum(
            start <= moment < end for moment in thread.cells.values()
        )
        if not any(
            start <= moment < end
            for moment in chain(
                (sample.time for sample in thread.usage.values()),
                (row[0] for row in thread.turns.values()),
                (row[1] for row in thread.commands.values()),
                (row[1] for row in thread.deliveries.values()),
                thread.cells.values(),
                (row[0] for row in thread.shakes),
            )
        ):
            continue
        usage = sorted(
            (row for row in thread.usage.values() if row.time < end),
            key=lambda row: row.time,
        )
        coverage[thread.role + "_threads_in_window"] += 1
        in_window = sum(sample.time >= start for sample in usage)
        coverage["threads_without_attributable_usage"] += not in_window
        if thread.legacy:
            coverage["legacy_only_threads_in_window"] += 1
            coverage["legacy_usage_responses"] += in_window
        else:
            coverage["typed_usage_responses"] += in_window
        checks, observed, waits, times, applied, potential = sections[thread.role]
        measure_checks(thread, usage, start, end, checks)
        measure_waits(thread, usage, start, end, observed, waits, times)
        measure_shake(thread, usage, start, end, applied)
        measure_potential(thread, usage, start, end, potential)
    summary = {}
    for role, (checks, observed, waits, times, applied, potential) in sections.items():
        summary[role] = dict(
            observed_checks=dict(checks),
            observed_process_completion=dict(observed),
            observed_wake_timing={
                key: latency(times[key])
                for key in ("next_turn_ms", "delivery_ms", "next_usage_ms")
            },
            hypothetical_cadence=simulate(waits),
            applied_shake=dict(applied),
            potential_context_reduction=dict(potential),
        )
    return dict(
        schema_version=1,
        window=dict(start_utc=iso_time(start), end_utc_exclusive=iso_time(end)),
        profile_homes=len(homes),
        coverage=dict(coverage),
        by_owner=summary,
        assumptions=ASSUMPTIONS,
    )


def print_text(report):
    window = report["window"]
    print(f"Codex Shake local estimate · {report['profile_homes']} profile home(s)")
    print(f"{window['start_utc']} through {window['end_utc_exclusive']} (end excluded)")
    print("\nCoverage")
    for key, value in report["coverage"].items():
        print(f"  {key.replace('_', ' ')} = {value:,}")
    labels = {
        "observed_checks": "Heuristic repeated-check flags",
        "observed_process_completion": "Observed process completion",
        "observed_wake_timing": "Observed wake timing (ms)",
        "hypothetical_cadence": "Hypothetical request cadence",
        "applied_shake": "Applied Shake and illustrative payback",
        "potential_context_reduction": "Potential context reduction",
    }
    for role, results in report["by_owner"].items():
        print(f"\n{role.title()} threads")
        for section, values in results.items():
            print("  " + labels[section])
            if section == "hypothetical_cadence":
                for label in ("all", "excluding_over_3h"):
                    print(f"    {label.replace('_', ' ')}")
                    for minutes, row in values[label].items():
                        print(
                            f"      {minutes} min · {row['requests']:,} requests in {row['waits']:,} waits"
                            f" · {row['input_token_proxy']:,} input proxy"
                            f" ({row['cached_input_token_proxy']:,} cached)"
                            f" · missing input/cache for {row['requests_missing_input']:,}/{row['requests_missing_cache']:,} requests"
                        )
                print(f"    Periods over 3h = {values['periods_over_3h']:,}")
            elif section == "observed_wake_timing":
                for metric, row in values.items():
                    sample = (
                        f"median {row['median_ms']}, p95 {row['p95_ms']}"
                        if row["count"]
                        else "unavailable"
                    )
                    print(
                        f"    {metric.removesuffix('_ms').replace('_', ' ')} · {sample} · n={row['count']:,}"
                    )
            else:
                for key, value in values.items():
                    print(f"    {key.replace('_', ' ')} = {value:,}")
    print("\nAssumptions")
    for assumption in report["assumptions"]:
        print(f"  {assumption}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--since", default="7d", help="Relative window, for example 7d or 12h"
    )
    parser.add_argument(
        "--codex-home",
        type=Path,
        action="append",
        help="Profile home. Repeat to combine homes.",
    )
    parser.add_argument(
        "--json", action="store_true", help="Print a share-safe JSON aggregate"
    )
    args = parser.parse_args()
    matched = re.fullmatch(r"([1-9][0-9]{0,5})([dhm])", args.since)
    if matched is None:
        parser.error("--since requires a duration such as 7d or 12h")
    amount = int(matched.group(1))
    unit = {"d": "days", "h": "hours", "m": "minutes"}[matched.group(2)]
    end = datetime.now(UTC).replace(microsecond=0)
    try:
        start = end - timedelta(**{unit: amount})
    except OverflowError:
        parser.error("--since starts before the supported calendar range")
    default_home = os.environ.get("CODEX_HOME") or "~/.codex"
    try:
        homes = sorted(
            {
                path.expanduser().resolve()
                for path in args.codex_home or [Path(default_home)]
            }
        )
        report = build_report(
            homes, timestamp(start.isoformat()), timestamp(end.isoformat())
        )
    except (OSError, RuntimeError, ValueError):
        parser.error("could not read the selected profile homes")
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print_text(report)


if __name__ == "__main__":
    main()
