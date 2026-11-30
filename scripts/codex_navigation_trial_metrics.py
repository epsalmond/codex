"""Privacy-preserving Prometheus snapshots from durable local trial receipts."""

import collections
import contextlib
import fcntl
import itertools
import json
import os
import tempfile
import time

from codex_navigation_trial_observation import CALL_SOURCES, TOKEN_KINDS

PREFIX = "codex_semantic_navigation_trial_"
ARMS = ("on", "off")
COHORTS = ("random", "paired")
PHASES = ("start", "resume")
STATUSES = ("completed", "failed", "cancelled", "timed_out", "abandoned")
COVERAGES = ("complete", "partial", "unavailable")
NAVIGATION = ("used", "unused", "unknown")
GRADES = ("correct", "incorrect")
BUCKETS = (5, 10, 20, 30, 60, 120, 300, 600, 1200, 3600)


@contextlib.contextmanager
def locked(path, blocking=True):
    with path.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | (0 if blocking else fcntl.LOCK_NB))
        yield


def atomic_write(path, body, mode=0o600):
    fd, temp = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as stream:
            stream.write(body)
            stream.flush()
            os.fchmod(stream.fileno(), mode)
            os.fsync(stream.fileno())
        os.replace(temp, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if os.path.exists(temp):
            os.unlink(temp)


def render(trials, now):
    counts = collections.Counter()
    durations = collections.defaultdict(list)
    for trial in trials:
        arm, cohort = trial["arm"], trial["cohort"]
        if arm not in ARMS or cohort not in COHORTS:
            raise ValueError("unrecognized trial labels")
        for run in trial["runs"]:
            phase, status = run["phase"], run["status"]
            if phase not in PHASES or status not in (*STATUSES, "running"):
                raise ValueError("unrecognized trial phase or status")
            key = (arm, cohort, phase)
            counts[("runs_started_total", *key)] += 1
            if status == "running":
                continue
            counts[("runs_terminal_total", *key, status)] += 1
            coverage, use = (
                run.get("usage_coverage", "unavailable"),
                run.get("navigation_use", "unknown"),
            )
            if coverage not in COVERAGES or use not in NAVIGATION:
                raise ValueError("unrecognized trial outcome")
            counts[("runs_usage_total", *key, coverage)] += 1
            counts[("runs_navigation_total", *key, use)] += 1
            grade = run.get("grade")
            if grade in GRADES:
                counts[("runs_quality_total", *key, grade)] += 1
            if status == "completed":
                durations[key].append(run["elapsed_seconds"])
            if coverage == "complete":
                for kind in TOKEN_KINDS:
                    counts[("tokens_total", *key, kind)] += run["tokens"][kind]
            for source in CALL_SOURCES:
                counts[("navigation_calls_total", *key, source)] += run.get(
                    "navigation_calls", {}
                ).get(source, 0)

    fields = ("arm", "cohort", "phase")
    groups = tuple(itertools.product(ARMS, COHORTS, PHASES))
    lines = [
        f"# TYPE {PREFIX}snapshot_timestamp_seconds gauge",
        f"{PREFIX}snapshot_timestamp_seconds {int(now)}",
    ]

    def emit(name, values, sample, extra=()):
        labels = ",".join(
            f'{label}="{value}"'
            for label, value in zip(fields + extra, values, strict=True)
        )
        lines.append(f"{PREFIX}{name}{{{labels}}} {sample}")

    for name, dimension, choices in (
        ("runs_started_total", (), ()),
        ("runs_terminal_total", ("status",), STATUSES),
        ("runs_usage_total", ("coverage",), COVERAGES),
        ("runs_navigation_total", ("use",), NAVIGATION),
        ("runs_quality_total", ("grade",), GRADES),
        ("tokens_total", ("kind",), TOKEN_KINDS),
        ("navigation_calls_total", ("source",), CALL_SOURCES),
    ):
        lines.append(f"# TYPE {PREFIX}{name} counter")
        values = (
            (key + (choice,) for key in groups for choice in choices)
            if dimension
            else groups
        )
        for key in values:
            emit(name, key, counts[(name, *key)], dimension)
    histogram = "run_duration_seconds"
    lines.append(f"# TYPE {PREFIX}{histogram} histogram")
    for key in groups:
        samples = durations[key]
        for bucket in BUCKETS:
            emit(
                histogram + "_bucket",
                key + (bucket,),
                sum(t <= bucket for t in samples),
                ("le",),
            )
        emit(histogram + "_bucket", key + ("+Inf",), len(samples), ("le",))
        emit(histogram + "_sum", key, f"{sum(samples):.6f}")
        emit(histogram + "_count", key, len(samples))
    return "\n".join(lines) + "\n"


def publish(state, path):
    if path.suffix != ".prom":
        raise ValueError("metrics path must use the .prom suffix")
    with locked(state / "metrics.lock"):
        trials = []
        for receipt in state.glob("*/receipt.json"):
            trial = json.loads(receipt.read_text())
            if not trial["runs"]:
                continue
            if trial["runs"][-1]["status"] == "running":
                # An active writer holds this lock across the CLI process. Never
                # wait for it with the publisher lock held.
                try:
                    with locked(receipt.parent / "run.lock", blocking=False):
                        trial = json.loads(receipt.read_text())
                        run = trial["runs"][-1]
                        if run["status"] == "running":
                            run["status"] = "abandoned"
                            atomic_write(receipt, json.dumps(trial) + "\n")
                except BlockingIOError:
                    pass
            trials.append(trial)
        atomic_write(path, render(trials, time.time()), 0o644)
