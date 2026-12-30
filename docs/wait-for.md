# Waiting without model polling

In a five-day sample, the result reached the conversation a median of
**121 ms** after recorded command completion across **101 completions**
whose agents had been between turns for at least five minutes beforehand.

Start one command that watches a build, CI check or other job through to
completion. The watcher can query the service on its own schedule. With
automatic delivery, Codex Shake passes the result to the agent even after
the agent ends its turn.

## What we observed

We analyzed two local profiles on one host from **December 14 through 18,
2026 PST**, including subagents. The records showed 178 command completions
after at least five minutes of runtime. We matched 171 to automatic process
results. Of the seven unmatched records, six had nonzero exit codes.

In 101 of the 171 matched cases, the agent had been between turns for at
least five minutes immediately before recorded command completion. In all
101, a new turn started without intervening user input. The result appeared
in the conversation, followed by a model response usage record in that turn.

| Event after recorded command completion        | Median | 95th percentile |
| ---------------------------------------------- | -----: | --------------: |
| Next turn started                              |  18 ms |           99 ms |
| Result recorded in the conversation            | 121 ms |          1.65 s |
| First subsequent model response usage recorded | 6.70 s |         13.69 s |

The clock starts when command completion is recorded after cleanup.
First-token latency and overall task duration require separate measurements.

Across the sample, we matched 2,009 automatic process results in 417 owning
threads. We excluded 690 Code Mode cell results because a cell can wrap a
process already counted. Of the process results, 362 reported a combined
15,617,496 bytes omitted by producer buffers and tail trimming. The
[serialized completion message](../README.md#automatic-process-and-cell-completion)
is capped at 3,072 bytes including metadata. Omitted bytes may be available
elsewhere, such as the initial tool output or a log.

In 33 cases across 21 agent threads, a command yielded and the same agent
used a separate Code Mode cell to finish a file or repository read in that
turn, at least ten seconds before the earlier command's recorded completion.
The count covers successful reads and excludes waits, polls and
still-running results.

## Run a command with a private log

With a Codex Shake build that includes `wait-for run`, run a build or
watcher once and keep its combined stdout and stderr in a private file.
The waiter supports Linux and macOS.

```sh
codex-shake wait-for run -- cargo test -p my-package
```

Pass the executable and arguments after `--`. The waiter runs them directly
with stdin closed. For pipelines or shell expansions, pass an explicit
shell. Use the project’s build wrapper or CI watcher when it already
provides the needed behavior.

The terminal summary includes the command status, exit code, elapsed time,
output size and log path. Logs live under
`${XDG_STATE_HOME:-$HOME/.local/state}/codex-shake/wait-for/`. Read the
relevant excerpt only when needed and delete retained logs when finished.
When the state directory is read-only or blocked by the sandbox, the waiter
uses a private directory under the system temporary directory. The log is
retained after exit, subject to the system's temporary-file cleanup policy.
`SIGINT` and `SIGTERM` cancel the command’s owned process group and return
130 and 143 respectively. Use a supervisor for a command that needs to
outlive its caller or creates independent process groups.

The child’s exit code is preserved. A signal exit uses 128 plus the signal
number. The summary labels errors before execution as `launch_error`
(126, or 127 for a missing executable) and waiter failures as
`runner_error` (125).

## Optional waiting guidance

A supported interactive session may show a one-time tip. Choose the packaged
skill or record your preference from another shell.

```sh
codex-shake wait-for guidance bundled
codex-shake wait-for guidance existing
codex-shake wait-for guidance skip
```

Use `bundled` to include the skill in fresh sessions with bundled skills
enabled. Use `existing` when your project or personal instructions already
cover waiting, or `skip` to dismiss the offer. The fork stores your choice
in its local state directory. The [recipes](shake-wait-for/references/recipes.md)
cover revision-pinned CI, reviews, merge observation and deployments.

## Try it with GitHub Actions

With an authenticated [GitHub CLI](https://cli.github.com/), ask the agent
to run one of these commands in the target repository. Replace the example
number with the PR number or workflow run ID.

```sh
gh pr checks 123 --watch
gh run watch 456789 --exit-status --compact
codex-shake wait-for run -- gh run watch 456789 --exit-status --compact
```

[`gh pr checks --watch`](https://cli.github.com/manual/gh_pr_checks) follows
the PR's checks. [`gh run watch --exit-status`](https://cli.github.com/manual/gh_run_watch)
returns a failure exit code if the selected workflow fails. Apply the
project's separate merge approval rules after checks pass.

Use a non-interactive command and have the tool return control to the agent
shortly after launch. Keep the watcher in the foreground of that tool call
so its exit reflects the job's outcome. Continue independent work or end
the turn. Inspect the exit status and relevant failure log when the result
arrives. A timeout or lost connection can leave the remote outcome unknown.

[Automatic delivery](../README.md#automatic-process-and-cell-completion)
depends on the session and tool. Interactive TTYs need manual collection.
If automatic delivery is unavailable, use a supported blocking collector.
A yielded tool call can return an initial session ID. Wait for a terminal
result before proceeding.

### Run independent jobs together

Start each job in its own `exec_command` call with `tty: false`, a short
initial yield and a `title`. For example, these independent jobs can run
concurrently while the agent works on something else.

| `title`                         | `cmd`                                         |
| ------------------------------- | --------------------------------------------- |
| Run local tests                 | `npm test`                                    |
| Watch GitHub Actions run 456789 | `gh run watch 456789 --exit-status --compact` |

Verify both terminal statuses before relying on the results. For verbose
builds, use a helper that writes a private log and returns its path with
the exit status. Keep the log in a restricted directory and read the
relevant error excerpt when needed.

### Wait through completion in `codex exec`

With work observation enabled, [`codex exec`](../codex-rs/exec/src/work_lifecycle.rs)
waits for finite jobs and pending results even after a root turn ends. It
can process later turns and exits after the last turn finishes and
outstanding finite work is drained. A session-owned service can run without
holding the drain open.

[Automatic completions](../README.md#automatic-process-and-cell-completion)
belong to their originating assignment. An explicit user turn can recover
retained root results. A late result cannot reopen a closed subagent.

A failing command reports its exit status to the agent. A [failed or
interrupted root turn](../codex-rs/exec/src/lib.rs) ends the exec drain
with exit status 1, even if an earlier turn produced a final message. In an
interactive root session, Esc pauses automatic delivery until the next
user message.

### Keep instructions in one place

If project or shared `AGENTS.md` guidance already covers waiter selection,
keep it there. Otherwise, add this instruction once and put command
examples in a skill or project runbook.

> For builds, checks, reviews and deployments, start the project's waiter
> or a CLI watch command once. Let it handle retries and status checks. When
> automatic delivery is available, continue independent work or end the turn.
> Verify the final result before proceeding.

## Choose a status watcher

For status checks on external services, choose a watcher with the right
revision and stopping condition. The sampled setup used these helpers.

| Target | Existing helpers | What to verify |
| ------ | ---------------- | -------------- |
| PR checks or workflow run | `gh pr checks --watch`, `gh run watch`, `wait-for-status` | Verify the intended commit and check set. A workflow failure log is available via `gh run view RUN_ID --log-failed`. |
| Review | `wait-for-codex-review`, `pr-monitor` | Track the expected commit and watch for a review, failed check or changed head. |
| Merge or deployment | `wait-for-status gh-merge`, project deployment watchers | Confirm the merge or active revision. A queued request is still pending. |

Each mode needs a target, a stopping condition and an explicit result. A
watcher may retry reads with backoff. Keep the original build, merge or
deployment outside that retry loop.

Keep durable supervision (`agent-job`), build routing (`codex-build`) and
authorized writes (`merge-pr`, `merge-pr-when-green`) separate. A repository's
merge command can call a waiter, verify the reviewed head and apply local
approval rules. A general watcher only observes.

## How much polling could this avoid?

The simulation uses matched process results from the same five-day
sample. Each row models an alternative schedule with one extra status-only
model request per interval while the agent is idle and work is running.
Estimated input tokens include cached input.

| Check interval | Hypothetical requests | Estimated input tokens |
| -------------- | --------------------: | ---------------------: |
| 1 minute       |                 4,028 |         465.33 million |
| 5 minutes      |                   715 |          83.95 million |
| 10 minutes     |                   320 |          38.02 million |
| 60 minutes     |                    36 |           4.43 million |

At five minutes, **113 idle periods across 65 threads** contributed checks.
The size of the last model request in each thread makes a large difference.

| Prior input tokens | Hypothetical requests | Estimated input tokens |
| ------------------ | --------------------: | ---------------------: |
| Under 100,000      |                   344 |          27.51 million |
| 100,000 to 199,999 |                   287 |          38.81 million |
| 200,000 or more    |                    84 |          17.63 million |

- **Long waits dominate.** The four idle periods longer than three hours,
  including overnight waits, account for 370 of the 715 checks and 46.78
  million input tokens. Excluding them leaves 345 requests and 37.17 million
  input tokens. Only one of the 84 checks at 200,000 or more remains.
- **Selected PR and CI waits.** Restricting the simulation to commands
  matching `gh-checks`, `gh-run`, `pr-monitor` or `merge-pr-when-green`,
  including wrapper invocations, yields 111 requests and 10.61 million
  input tokens. This scenario restarts the clock after filtering.

A delivery count covers only some helper use. Across all recorded command
completions in the period, 32 invocations were explicit merge attempts with a
PR argument. Of those, 28 used `scripts/merge-pr`, two used
`merge-pr-when-green` and two used `gh pr merge`. Only 18 of the 28
`scripts/merge-pr` attempts matched automatic process results. The other ten
contribute no time to the simulation. Attempts include retries and failures.

### How to calculate the estimate

1. Select completion messages by delivery time in the owning thread and
   deduplicate by message ID. Match each process to its recorded command by
   owner, call ID and process ID. Use the recorded end time and duration to
   reconstruct its runtime.
2. Within each thread, combine overlapping runtimes. Intersect those ranges
   with the time between a completed turn and the next turn starting. Count
   different agents independently because each has its own context.
3. Start the clock at the beginning of each uninterrupted idle wait. Count
   checks strictly before it ends. At each check, use the most recent
   per-response `input_tokens` in that thread, which already includes cached
   input. Exclude the final request that handles the result.

For example, an idle wait of exactly 60 minutes at a five-minute cadence
gives 11 intermediate checks, at minutes 5 through 55. With 200,000 input
tokens per check that would be 2.2 million input tokens.

The estimate assumes the model would otherwise submit periodic requests.
A long blocking collector can also avoid those requests. Automatic
delivery lets the agent yield while the watcher runs. The matched results
include jobs that failed or were interrupted.

At the simulated five-minute checks, the most recent real request was a
median of 65 minutes old. Of the estimated input tokens, 99.37% had been
cached **when the prior requests ran**. Future cache hits, quota usage, cost
and time savings require separate measurements. The underlying session
logs remain private.

## Regression testing

Run the quota-free local-mock regression suite for automatic completion,
nested wake delivery, and polling guards with `just test-no-polling`. See
[no-polling-tests.md](no-polling-tests.md) for prerequisites, selected
coverage, and limits.

## What to compare next

For a controlled comparison, pair runs with the same task, model, and acceptance
tests. Record whether a child inherits its parent's history, how much rebriefing
it needs, and total recorded input and output across the tree. The history
defaults differ at the source revisions below and both are configurable.
[Codex Shake spawn defaults](https://github.com/epsalmond/codex/blob/c6c14497712f97f097a395d9bd2d279823b8fb8b/codex-rs/core/src/tools/handlers/multi_agents_v2/spawn.rs#L244-L257).
[Upstream spawn defaults](https://github.com/openai/codex/blob/fe973433d0067549b7a9ac483af722466478017d/codex-rs/core/src/tools/handlers/multi_agents_v2/spawn.rs#L239-L252).

Measure cache rebuilds and recovery from Shake separately. Include failed
parent turns with children still running, and record when the user actually
gets a complete answer. Comparisons of semantic navigation should use the
same repository revision and acceptance test.
