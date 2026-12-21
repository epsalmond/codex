---
name: codex-shake-wait-for
description: Wait for a build, CI check, review, merge observation, deployment observation, or other finite command in Codex Shake.
---

Use the project's waiter or existing project guidance first. For a local command
without a waiter, use `codex-shake wait-for run -- COMMAND ARG ...` on Linux or
macOS when the command is available. For GitHub Actions, use `gh pr checks
NUMBER --watch` or `gh run watch RUN_ID --exit-status --compact` if those provide
the result the task needs.

- Start one foreground watcher per target with a non-TTY tool call. Yield
  control to the agent while the watcher runs. In Code Mode, await the child
  tool result through the enclosing cell; keep the process classified as
  finite work. A script can make its own status queries.
- Follow the current tool description. If automatic terminal delivery is
  available, continue independent work or end the turn. If unavailable, use
  the tool's supported blocking collector. A session or cell ID is only a
  handle to ongoing work. Stop the watcher if its result is no longer needed.
- Act on the exit status and check the intended revision or target. Read the
  relevant excerpt of the full log when the summary is insufficient. Treat a
  timeout, changed revision or unavailable watcher as an inconclusive result
  until independently verified.

Read [recipes](references/recipes.md) when you need a worked example or an
observation contract for a remote outcome.
