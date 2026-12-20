# Waiting without model polling

A CI check can run for an hour without asking the model for a status update.
Start one command that watches the job until it finishes. The command can
query the CI service as often as needed. In sessions with automatic delivery,
Codex Shake sends the result when the command exits, even if the agent has
ended its turn.

In [one five-day sample](#how-much-polling-could-this-avoid), checking every
five minutes during idle waits would have added **715 model requests**.
Four long waits account for more than half of that estimate.

## Try it with GitHub Actions

With an authenticated [GitHub CLI](https://cli.github.com/), ask the agent
to run **one** of these commands in the target repository. Replace the example
number with the PR number or workflow run ID.

```sh
gh pr checks 123 --watch
gh run watch 456789 --exit-status --compact
```

[`gh pr checks --watch`](https://cli.github.com/manual/gh_pr_checks) follows
the PR's checks. [`gh run watch --exit-status`](https://cli.github.com/manual/gh_run_watch)
returns a failure exit code if the selected workflow fails. A successful check
doesn't grant permission to merge.

Use a non-interactive command and have the tool return control to the agent
shortly after launch. Keep the watcher in the foreground of that command
so its exit reflects the job's outcome. Let the
agent work on other tasks or end its turn. Inspect the exit status and any
failure log when the result arrives. A timeout or lost connection leaves the
job's outcome unknown.

[Automatic delivery](../README.md#automatic-process-and-cell-completion)
depends on the session and tool. Interactive TTYs need manual collection.
If automatic delivery is unavailable, use a supported blocking collector.
An initial session ID alone is no evidence of success.

### Keep instructions in one place

The harness already describes how it delivers results. If your project or
shared `AGENTS.md` covers waiter selection, keep that guidance there. Otherwise
you can add this short instruction once, with command examples in a skill or
project runbook that the agent can read when needed.

> For builds, checks, reviews and deployments, prefer the project's waiter
> or a CLI watch command. Start it once and let it handle retries and status
> checks. When automatic delivery is available, continue independent work or
> end the turn. Verify the final result before proceeding.

## What belongs in a general `wait-for` helper?

The following inventory describes **external helpers in the sampled setup**.
The proposed modes illustrate how to consolidate them. Codex Shake does
not ship these commands.

| Proposed mode | Existing helpers | What one invocation should do |
| --- | --- | --- |
| `run -- COMMAND` | `wait-for-build` | Run once, save a private log and return the exit code and log path. |
| `checks` or `run-status` | `wait-for-status gh-checks`, `wait-for-status gh-run`, `ci-logs` | Watch a PR or run, handle pending checks and return a short failure excerpt with the full log location. |
| `review` or `pr` | `wait-for-codex-review`, `pr-monitor` | Track the expected commit and return when a review, failed check or changed head needs attention. |
| `merged` or `deployed` | `wait-for-status gh-merge`, deployment watchers | Confirm the merge or deployment for the intended revision and distinguish a queued request from completion. |

Each mode needs a target, a stopping condition and an explicit result. A
watcher may retry reads with backoff. It must never repeat the original build,
merge or deployment to check its status.

Keep durable supervision (`agent-job`), build routing (`codex-build`) and
authorized writes (`merge-pr`, `merge-pr-when-green`) separate. A repository's
merge command can call a waiter, verify the reviewed head and apply local
approval rules. A general watcher only observes.

## How much polling could this avoid?

We analyzed two local profiles on one host from **December 14 through 18,
2026 PST**, including subagents. We found **2,009 automatic process results**
across **417 owning threads**. Of those processes, 171 ran for at least five
minutes. We excluded 690 Code Mode cell results because a cell can wrap a
process already counted.

**A delivery count misses some helper use.** Across all completed shell
commands in the same period, we identified 32 explicit merge attempts by
checking the invoked command and its PR argument. Of those, 28 used
`scripts/merge-pr`, two used `merge-pr-when-green` and two used `gh pr merge`.
Only 18 of the 28 `scripts/merge-pr` attempts had a matching automatic
process result. The other ten contribute no time to this estimate. Retries
can target the same PR, and a command can fail.

The table models one extra status-only model request per interval while the
agent is idle and work is running. The estimates include cached input.

| Check interval | Hypothetical requests | Estimated input tokens |
| --- | ---: | ---: |
| 1 minute | 4,028 | 465.33 million |
| 5 minutes | 715 | 83.95 million |
| 10 minutes | 320 | 38.02 million |

At five minutes, **113 idle periods across 65 threads** contributed checks.
The size of the last model request in each thread makes a large difference.

| Prior input tokens | Hypothetical requests | Estimated input tokens |
| --- | ---: | ---: |
| Under 100,000 | 344 | 27.51 million |
| 100,000 to 199,999 | 287 | 38.81 million |
| 200,000 or more | 84 | 17.63 million |

- **Long waits dominate.** Excluding the four idle periods longer than three
  hours leaves 345 requests and 37.17 million input tokens. Only one of the
  84 checks at 200,000 or more remains.
- **PR and CI waits alone.** Restricting the same simulation to commands
  matching `gh-checks`, `gh-run`, `pr-monitor` or `merge-pr-when-green` yields
  111 requests and 10.61 million input tokens. This separate calculation
  restarts the clock after filtering. Don't add it to the overall estimate.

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

**What the estimate means.** The simulation covers delivered process
results only. Some jobs failed or were interrupted. The comparison assumes
a model would otherwise check on schedule. A blocking collector could also
avoid those requests.

At the simulated five-minute checks, the most recent real request was a
median of 65 minutes old. About 99% of the input tokens used in the estimate
had been cached **when those requests ran**. These totals cannot predict
future cache hits, quota usage, cost or time saved. The underlying session
logs remain private.
