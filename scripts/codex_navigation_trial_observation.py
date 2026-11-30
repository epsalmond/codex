"""Read one embedded Codex execution's native usage and safe tool metadata."""

import collections
import datetime as dt
import json
import re
import uuid

TOKEN_KINDS = ("fresh_input", "cached_input", "cache_write_input", "output")
CALL_SOURCES = ("direct", "code_mode")
FIELD = re.compile(r'(?:^|\s)([\w.]+)=("(?:[^"\\]|\\.)*"|\S+)')
TRACE_PREFIX = re.compile(r"^\S+\s+INFO\s+codex_otel\.trace_safe:\s+")


def token_values(values):
    total, cached, written, output = values
    if (
        any(type(value) is not int or value < 0 for value in values)
        or cached + written > total
    ):
        raise ValueError("invalid usage counters")
    return total - cached - written, cached, written, output


def trace_fields(line):
    match = TRACE_PREFIX.match(line)
    if match:
        return {
            key: value.strip('"') for key, value in FIELD.findall(line[match.end() :])
        }
    return {}


def trace_summary(path):
    profiles = collections.defaultdict(dict)
    responses = collections.defaultdict(collections.Counter)
    calls = {}
    started = set()
    bad_usage = bad_navigation = False
    with path.open(errors="replace") as trace:
        for line in trace:
            fields = trace_fields(line)
            thread = fields.get("conversation.id")
            match fields.get("event.name"), fields.get("event.kind"):
                case "codex.conversation_starts" | "codex.turn_ttft", _ if thread:
                    started.add(thread)
                case "codex.turn_profile", _:
                    if thread and fields.get("turn_id"):
                        try:
                            requests = int(fields["sampling_request_count"])
                            retries = int(fields["sampling_retry_count"])
                            if requests < 0 or retries != 0:
                                raise ValueError("sampling coverage is ambiguous")
                            turn = fields["turn_id"]
                            if profiles[thread].setdefault(turn, requests) != requests:
                                raise ValueError("conflicting sampling profiles")
                        except (KeyError, ValueError):
                            profiles[thread][fields["turn_id"]] = None
                            bad_usage = True
                    else:
                        bad_usage = True
                case "codex.sse_event", "response.completed":
                    try:
                        usage = token_values(
                            tuple(
                                int(fields[key])
                                for key in (
                                    "input_token_count",
                                    "cached_token_count",
                                    "cache_write_token_count",
                                    "output_token_count",
                                )
                            )
                        )
                        if not thread:
                            raise ValueError("missing response thread")
                        responses[thread][usage] += 1
                    except (KeyError, ValueError):
                        bad_usage = True
                case "codex.tool_call_received", _ if (
                    fields.get("tool_name") == "semantic_navigation"
                ):
                    namespace = fields.get("tool_namespace")
                    if not namespace:
                        bad_navigation = True
                    if namespace != "functions":
                        continue
                    identity = (thread, fields.get("call_id"))
                    source = fields.get("tool_source")
                    if (
                        all(identity)
                        and source in CALL_SOURCES
                        and calls.get(identity, source) == source
                    ):
                        calls[identity] = source
                    else:
                        bad_navigation = True
    return started, profiles, responses, calls, bad_usage, bad_navigation


def records(path):
    with path.open() as stream:
        for line in stream:
            yield json.loads(line)


def cli_result(path):
    root = None
    complete = False
    for event in records(path):
        if event.get("type") == "thread.started":
            if root is not None:
                raise ValueError("multiple root threads in exec output")
            root = str(uuid.UUID(event["thread_id"]))
        elif event.get("type") == "turn.completed":
            complete = True
    return root, complete


def find_rollout(home, thread):
    identifier = uuid.UUID(thread)
    if identifier.version != 7:
        raise ValueError("expected a time-ordered Codex thread ID")
    date = dt.datetime.fromtimestamp(
        (identifier.int >> 80) / 1000, dt.timezone.utc
    ).date()
    # Rollout filenames use the host's civil date, which can differ from UTC.
    matches = []
    for offset in (-1, 0, 1):
        directory = (
            home / "sessions" / (date + dt.timedelta(days=offset)).strftime("%Y/%m/%d")
        )
        matches.extend(directory.glob(f"rollout-*-{thread}.jsonl"))
    if len(matches) != 1:
        raise ValueError("active rollout missing or ambiguous")
    return matches[0]


def rollout_usage(home, root, thread, start, end):
    unique = {}
    completed = set()
    entries = records(find_rollout(home, thread))
    first = next(entries, {})
    meta = first.get("payload", {})
    if first.get("type") != "session_meta" or meta.get("id") != thread:
        raise ValueError("incorrect rollout identity")
    for entry in entries:
        if entry.get("type") not in {"event_msg", "token_usage_record"}:
            continue
        data = entry["payload"]
        if entry["type"] == "event_msg" and data.get("type") not in {
            "task_complete",
            "turn_complete",
            "turn_aborted",
        }:
            continue
        timestamp = dt.datetime.fromisoformat(entry["timestamp"]).timestamp()
        if not start <= timestamp <= end:
            continue
        if entry["type"] == "token_usage_record":
            if data["thread_id"] != thread or data["session_id"] != root:
                # Forked rollouts can contain copied history from other threads.
                continue
            key = data["response_id"]
            turn = data["turn_id"]
            if not key or not turn:
                raise ValueError("missing response or turn identity")
            usage = data["usage"]
            value = token_values(
                (
                    usage["input_tokens"],
                    usage["cached_input_tokens"],
                    usage.get("cache_write_input_tokens", 0),
                    usage["output_tokens"],
                )
            )
            if unique.setdefault(key, (turn, value)) != (turn, value):
                raise ValueError("conflicting response usage")
        elif data.get("turn_id"):
            completed.add(data["turn_id"])
    by_turn = collections.Counter(turn for turn, _ in unique.values())
    usage = collections.Counter(value for _, value in unique.values())
    return by_turn, usage, completed


def observe(events, trace, home, start, end):
    root, complete = cli_result(events)
    started, profiles, responses, calls, bad_usage, bad_navigation = trace_summary(
        trace
    )
    threads = started | set(profiles) | set(responses) | {thread for thread, _ in calls}
    covered = bool(complete and root in profiles)
    observed = collections.Counter()
    for thread in threads:
        try:
            by_turn, native, completed = rollout_usage(home, root, thread, start, end)
            expected = profiles[thread]
            # Token records and usage traces both omit responses without usage.
            # Require independent per-turn sampling counts and agreement with
            # the usage trace. A prewarm marker cannot explain a missing sample.
            if native != responses[thread] or any(
                expected.get(turn) != by_turn[turn]
                for turn in expected.keys() | by_turn.keys()
            ):
                bad_usage = True
            observed.update(native)
            if not expected or not expected.keys() <= completed:
                covered = False
        except (OSError, ValueError, KeyError, TypeError):
            covered = False
            observed.update(responses[thread])
    totals = {
        kind: sum(value[index] * count for value, count in observed.items())
        for index, kind in enumerate(TOKEN_KINDS)
    }
    coverage = "unavailable"
    if observed:
        coverage = "complete" if covered and not bad_usage else "partial"
    navigation = {
        source: sum(item == source for item in calls.values())
        for source in CALL_SOURCES
    }
    use = "used" if calls else "unused" if covered and not bad_navigation else "unknown"
    return {
        "thread_id": root,
        "turn_completed": complete,
        "threads_observed": len(threads),
        "usage_coverage": coverage,
        "tokens": totals,
        "navigation_use": use,
        "navigation_calls": navigation,
    }
