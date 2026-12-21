# Waiting recipes

## Local builds and tests

Use a project wrapper if it already handles logs, prerequisites, build hosts
or queueing. Otherwise launch a single finite command.

```sh
codex-shake wait-for run -- npm test
```

The waiter runs the named executable directly with stdin closed. The terminal
summary includes the exit code and a private log location. Save the path when
it is needed later. Logs can include credentials emitted by the wrapped command,
so inspect only the relevant excerpt and avoid sending the whole file elsewhere.
A waiter covers the local process group. Use a project supervisor for durable
jobs or a backend with independent cancellation.

## GitHub CI

With an authenticated GitHub CLI, specify the repository and exact PR or run.
For a PR, record the expected head and required check set ahead of time, then
verify them again when the watcher returns. For a workflow run, record the run
ID, revision and attempt. GitHub CLI can fetch the failed steps after completion.

```sh
gh pr checks 123 --repo OWNER/REPO --watch
gh run view 456789 --repo OWNER/REPO --json attempt,headSha,status,conclusion
gh run watch 456789 --repo OWNER/REPO --exit-status --compact
gh run view 456789 --repo OWNER/REPO --attempt 1 --log-failed
```

A successful watcher covers the checks that were visible to it. Follow the
project's separate review and merge rules, including proof that expected checks
registered and ran. After watching a run, read its status, conclusion, head
and attempt again. A new attempt makes the earlier result inconclusive. Use
`--log-failed --attempt` for that exact failed attempt. See the [workflow
watch](https://cli.github.com/manual/gh_run_watch) and [run
details](https://cli.github.com/manual/gh_run_view) manuals.

## Observe review or merge

Prefer the project's existing observer for the exact PR and head. Where an
authorized GitHub event subscription exists, listen with the subscription ID.

```sh
gh event listen --subscription SUBSCRIPTION_ID --timeout 30m
gh pr view 123 --repo OWNER/REPO --json headRefOid,reviewDecision,state,mergedAt,mergeCommit
```

Match the subscription to the intended PR and event types. A review
subscription watches review submissions, and a merge observer watches PR state
changes. Read the PR when the listener attaches and after an event or
reconnect. Events are notifications and can be missed during a disconnect.
For a requested review, check that the review applies to the expected
revision. For merge, require the intended head and a merged state. A closed PR
or an approval for a superseded head calls for a different disposition. Treat
a timeout or disconnect as an observation error until readback establishes
the result. GitHub Enterprise Server and older GitHub CLI builds may need the
project's observer. Creating a subscription or merging requires its own
authorization. See the [GitHub CLI event manual](https://cli.github.com/manual/gh_event_listen).

## Observe deployment

Watch the active deployment's exact target and revision. An accepted queue
entry or successful pipeline step can precede a rollout. For a Kubernetes
Deployment, pin the namespace, context and rollout revision after confirming
that revision belongs to the intended artifact.

```sh
codex-shake wait-for run -- kubectl --context CONTEXT --namespace NAMESPACE rollout status deployment/APP --revision=42 --timeout=10m
```

A replaced revision, timeout or access failure requires a readback. Use the
platform's health and revision checks for final acceptance. See the
[kubectl rollout status manual](https://kubernetes.io/docs/reference/kubectl/generated/kubectl_rollout/kubectl_rollout_status/).

## Sessions and tools

Use the tool's documented collection semantics. Automatic non-TTY completions
belong to the launching agent or assignment. A completion can wake an idle
agent while its assignment remains open. A task child should read its own
result before sending its final report. An interactive TTY typically needs
manual collection. Compatibility mode preserves polling tools. When a tool
or context cannot deliver a result automatically, a blocking collector can
wait for terminal status without repeated model checks.
