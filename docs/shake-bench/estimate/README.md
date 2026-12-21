# Estimate your local Codex usage

With a Codex Shake package that includes the estimator and Python 3.11 or
newer on PATH, run the following command.

```sh
codex-shake estimate --since 7d
```

The default scope is `CODEX_HOME` or `~/.codex`. Use `--codex-home DIRECTORY`
to select a different home, or repeat the option to combine profiles. Either
official Codex or Codex Shake sessions can be included. The report prints the
window in UTC, including its exclusive end, and counts root and child threads
independently. It reads only rollout files under `sessions` and
`archived_sessions`. It makes no network or model calls and reads no auth
files. `--json` prints the same data as a versioned aggregate without paths,
IDs, titles, prompts, commands, or per-session records.

Coverage follows the first session metadata and event timestamps. Multiple
copies of a thread use the copy with the newest event, then the most typed
usage records when tied. Gzip is supported, and Python 3.14's standard library
enables zstd reads. Unsupported files and missing joins are counted. Recent
rollouts can contain richer events than older ones. A missing match or zero
observations may reflect incomplete history.

- **Heuristic repeated-check flags** use the pinned Nenpi classifier within a
  thread and prompt group. A `pure_poll` flag means the last two matching
  results agreed. A `watch` flag means earlier results varied or were
  unavailable. A mixed response includes other work or multiple kinds of
  flags. Repeated reads can be legitimate. The flags describe recorded
  behavior and cannot establish why a call ran or what a different workflow
  would save.
- **Observed process delivery and wake latency** match the owning thread,
  launch turn, call and process, and exclude cell messages. The estimate reads
  command items in paginated rollouts and compatible older completion events,
  counting a command once when both formats record the same identity. Wake
  latency requires an idle interval of at least five minutes and a subsequent
  turn without intervening user input. Coverage counts unique Code Mode cell
  messages in the selected window. The clock starts at recorded command
  completion, after cleanup, and stops at the named record in the rollout.
- **Hypothetical check cadence** tests 1, 5, 10 and 60 minutes between checks.
  It uses periods when matched commands were running and their owners were
  between turns, merges overlaps within an owner, and excludes the final
  check at the completion boundary. Input proxy values use the most recent
  recorded request before the wait, including cache reads. Missing input
  and cached records are counted. The outlier view excludes periods over
  three hours.
- **Applied Shake** pairs nearby requests around a recorded Shake when model
  and prompt scope match. The report counts observed input drops. The
  illustrative payback counts later calls in the same prompt and compares
  extra uncached tokens at the first call with avoided tokens at the measured
  reduction per call, treating both equally. Cold-resume markers assume the
  cache had already expired.
- **Potential context reduction** tests an independent output-size policy on
  continuously growing context. It counts eligible prompt groups and shows
  the largest single candidate drop. It uses four characters per estimated
  token, 16,000 protected recent tokens, a 512-token minimum candidate, and
  a 120-token stub. It excludes prompt groups with an observed Shake. This
  approximation does not simulate the fork's actual compaction threshold.

Each section answers a different question. They overlap and cannot be added
to estimate quota use, money, or time saved. For measured historical data and
the limits of a polling counterfactual, see the [waiting guide](../../wait-for.md).

## Legacy threshold simulator

`codex-shake-estimate --since 168` remains available where packaged. It models
a context threshold against unshaken plain JSONL sessions selected using file
modification time. Its time unit is hours, and it analyzes each selected
session in full. It has a distinct output and measures a different population.

## Classifier provenance

`nenpi_contract/command_classification.py` and `command-classification.json`
are from Nenpi commit `0d9b97d4fb4251283824609a4cab11f5d7d47107`.
`nenpi_contract/activity_model.py` adapts the literal Code Mode reader from
Nenpi's `tool_activity.py` and `activity_model.py`. The release package
includes the [MIT licence](nenpi_contract/LICENSE).

This estimator supports Codex rollouts and uses a separate response-attribution
policy. Each earlier model response contributes at most one match for a target.
A response containing a write clears its check history because tool order
within a response may be ambiguous. Unattributed tool batches are excluded.
Code Mode projection uses literal calls and treats unrecognized arguments as
unknown. Legacy token counters provide a narrower fallback when per-response
usage is absent. The resulting totals can differ from Nenpi's full reports.
