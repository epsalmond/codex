# Codex Shake

Codex Shake is a fork of OpenAI's Codex CLI for long-running work. An
eligible agent can resume when a non-interactive command or child agent
finishes. Shake trims older tool output before compaction and keeps the
original output in local artifacts the agent can retrieve.

## Quickstart

Start `codex-shake` and give it a build or test that normally takes time.

> Run the project's test command once as a finite, non-interactive task.
> While it runs, continue any independent work. When the result arrives,
> report the exit status and inspect a relevant log excerpt if it failed.

On Linux and macOS, builds that include the native waiter can retain combined
stdout and stderr in a private log. Substitute the command for your project.

```sh
codex-shake wait-for run -- cargo test -p my-package
```

Use the project's wait wrapper when one exists. See the [waiting
guide](docs/wait-for.md) for supported tools, optional guidance and manual
collection when automatic delivery is unavailable.

### Measure your own usage

On a build that includes the unified offline estimator, with Python 3.11
or newer on PATH, run:

```sh
codex-shake estimate --since 7d
```

The command reads local session files for the selected profile. It reports
heuristic repeated-check flags, automatic deliveries, hypothetical polling
cadences, and context reduction. Use `--json` for a shareable aggregate.
Older fork builds may ship the [threshold
simulator](docs/shake-bench/estimate/README.md#legacy-threshold-simulator)
as `codex-shake-estimate --since 168`. The simulator answers a different
question about context reduction.

### What we measured

Across two local profiles from December 14 through 18, 2026 PST, the
result reached the conversation a median of **121 ms** after command
completion in **101** matched cases where the agent had been between
turns for at least five minutes. A five-minute hypothetical cadence
produced **715** requests across a separate set of observed idle intervals,
or **345** after excluding four intervals over three hours. A blocking
collector can also avoid repeated model requests. See the [pinned
evidence and methods](https://github.com/epsalmond/codex/blob/0186eb71515ac032cb39091a854a508c5310a579/docs/wait-for.md).

### Installing codex-shake

Codex Shake installs beside the official `codex` and uses the same
`~/.codex` by default, including configuration, sign-in, and sessions.
Set `CODEX_HOME` to a separate directory if you want a separate profile.
The fork ships Apple Silicon macOS and x86_64/ARM64 Linux builds. Windows
x86_64 has a [development build](#windows-development-build).

Install the newest published fork build, including prereleases, with the
shell installer.

```sh
curl -fsSL https://raw.githubusercontent.com/epsalmond/codex/main/install.sh | sh
```

The script installs releases under `~/.local/share/codex-shake` and adds
`codex-shake` and `codex-shake-update` to `~/.local/bin`. Homebrew is also
available.

```sh
brew install epsalmond/codex-shake/codex-shake
```

On Debian or Ubuntu x86_64, download the latest `.deb` from the
[GitHub releases](https://github.com/epsalmond/codex/releases) and install it
with `sudo dpkg -i ./codex-shake_<version>_amd64.deb`.

To update, run `codex-shake-update` (script install),
`brew upgrade epsalmond/codex-shake/codex-shake` (Homebrew), or install the
newest `.deb`. The [fork release notes](https://github.com/epsalmond/codex/releases)
list the changes in each build.

Run `codex-shake` and sign in as described in
[Using Codex with your ChatGPT plan](#using-codex-with-your-chatgpt-plan).

### Building codex-shake from a commit

To try a commit before its release is published, build and install it on the
machine that will run it (Linux x86_64/ARM64 or macOS arm64):

```sh
scripts/shake-local-install.sh --dry-run <commit>   # print version, tag, and plan
scripts/shake-local-install.sh <commit>
scripts/shake-local-install.sh --host mbp <commit>  # run it on another machine over ssh
```

The script builds in a fresh worktree with the same steps as the release
workflow and installs the result next to the published releases under
`~/.local/share/codex-shake/<tag>`. It then points `current` at it and records
the switch in `last-local-deploy.json`. The tag sorts just below the official
release for the same commit, so `codex-shake-update` moves to that release
once it is published. It needs Rust and Python 3.11 or newer. On Linux it also
needs `pkg-config` and `libcap-dev` to build `bwrap`. Without them, it reuses
the installed release's `bwrap` when the `bwrap` sources haven't changed since
that release. The build directory is removed on success; see
[local builds](docs/shake-build-identity.md#local-builds) for how to keep it and
what happens after a failure.

To roll back, point `current` at an earlier release directory. The previous
target is `oldTarget` in `last-local-deploy.json`:

```sh
ln -sfn <older-tag> ~/.local/share/codex-shake/current
```

The first build of each commit gets few sccache hits. Development builds keep
the workspace version at `0.0.0`, and stamping the release version changes
every workspace crate, so only third-party dependencies come from the cache.

### Windows development build

Install [GitHub CLI](https://cli.github.com) and run `gh auth login` first.
Download [codex-shake-update.bat](https://raw.githubusercontent.com/epsalmond/codex/main/codex-shake-update.bat)
and [codex-shake-update.ps1](https://raw.githubusercontent.com/epsalmond/codex/main/codex-shake-update.ps1)
into the folder where you want Codex installed. In PowerShell, run:

```powershell
cd 'C:\Tools\codex-shake'
.\codex-shake-update.bat
.\bin\codex.exe --version
```

For later updates, close any running Codex processes and run the batch file
from that folder again. It downloads the latest successful `fork-ci.yml`
push build on `main`, verifies the ZIP's SHA-256 checksum, and
extracts into your current folder, overwriting matching files. The ZIP
includes both updater scripts. These are development builds; GitHub Actions
artifacts expire after 14 days, so an expired artifact needs a new successful
push build.

### What codex-shake does by default

- **Composer word completion** suggests the rest of a word as you type in the
  terminal. See [Composer word completion](docs/config.md#composer-word-completion)
  for shortcuts, local vocabulary, and the setting to turn it off.
- **Auto-shake** frees context before compaction is needed. When a session
  reaches its model's threshold, or resumes after the prompt cache has
  expired, it replaces older tool outputs with short placeholders, without
  asking a model to summarize. Each removed output is saved under
  `~/.codex/artifacts/<thread-id>/`, and its placeholder names that file so
  the model can search it. To turn auto-shake off for every model, add this to
  `~/.codex/config.toml`:

  ```toml
  [auto_shake]
  threshold = "off"

  [auto_shake.models."gpt-5.6"]
  threshold = "inherit"

  [auto_shake.models."gpt-6-astra"]
  threshold = "inherit"
  ```

  See [Shake](codex-rs/docs/shake.md#auto-shake) for triggers, per-model
  thresholds, and manual `/shake`.
- **Subagent context reduction** keeps each subagent under a context cap: a
  child shakes, then compacts, when it reaches the cap. See
  [subagents](codex-rs/docs/shake.md#subagents).
- **Agent, parent, and `/context` controls** let any agent (with or without
  multi-agent collaboration enabled) inspect and tune its own — or a loaded
  direct/transitive open descendant's (via optional `target`) — automatic
  Shake, compaction, post-turn compaction, and child-reduction thresholds via
  `get_context_settings` and `update_context_settings`, let parents trigger
  safe-boundary Shake (`shake_agent`, with optional read-only `preview: true`)
  and compaction (`compact_agent`) on loaded open descendants without
  interrupting active work (delivering correlated results via queue-only
  inter-agent messages), and let operators trigger child maintenance from v2
  RPCs or the `/subagents` picker (`m` compact, `h` shake, rebindable under
  `[tui.keymap.subagents]`). In the TUI, run `/context` (or open `/config` →
  `Sessions` → `Context settings`) to inspect effective limits, model/window
  basis, revision/pending status, and captured usage, edit any supported
  setting, or reset the thread back to its baseline. To manage a loaded open
  child thread, select it in `/subagents` (or with `Alt+Left`/`Alt+Right`) and
  run `/context`. Edits apply at the next uncaptured request boundary without
  starting a turn, running `/shake` or `/compact`, or rewriting `config.toml`.
  See [thread context selections](codex-rs/docs/shake.md#thread-context-selections)
  and [explicit child Shake and Compact](codex-rs/docs/shake.md#explicit-child-shake-and-compact).
- **Wake mode** lets an agent wait for its subagents without polling: each
  child report starts a new turn on its parent. This covers interactive roots,
  `codex-shake exec` roots, and MultiAgentV2 child agents at every depth; exec
  stays open until the whole agent tree is idle. See
  [wake mode](#wake-mode-for-multi-agent-orchestrators).
- **Typed subagent reports** let a subagent message its ancestors only to say
  it is blocked, to answer a question, or to deliver its final result; a task
  agent closes after its final report. See
  [typed subagent reports](#typed-subagent-reports).
- **Automatic process and cell completion** delivers eligible non-TTY
  command and Code Mode results to the owning agent when they finish. See
  [automatic process and cell completion](#automatic-process-and-cell-completion).

For prompts that put these to work, see
[Getting the most out of codex-shake](RELEASE_NOTES.md#getting-the-most-out-of-codex-shake).

For operator-managed saved-file definition and reference lookup, see
[Native semantic navigation](docs/semantic-navigation.md), including server
registration, Linux service setup, limits, and service-down behavior.

### Statusline items

The default TUI status line uses `model` (a short model label when the catalog
provides one), `current-dir`, `thread-name`, `weekly-reset`, and
`last-response-clock`. The bundled model catalog includes short labels for
common Codex models, including `luna`, `sol`, and `astra`. A custom catalog can
override a label with `short_name`; when it is absent, the full `display_name`
is shown.

`weekly-reset` shows the local time your weekly usage window resets, and
`last-response-clock` shows when the latest live response in this session
completed. These items stay hidden until they have data; `weekly-reset` never
shows for API-key logins, which have no rate-limit windows. The optional
`context-window-usage` item shows current context tokens over the model's
context window (for example, `143K/823K`), while `active-subagents` shows the
number of working descendants of the displayed thread. Add optional items via
`/statusline` or `tui.status_line`. To remove default items, uncheck them in
`/statusline`, or set your own list in `tui.status_line` in
`~/.codex/config.toml`.

Enable **Compact formatting** in `/statusline` to shorten labels and spacing
for the selected fields. This TOML example enables it for eleven fields.

```toml
[tui]
status_line = [
  "compact",
  "run-state",
  "active-subagents",
  "model",
  "project-name",
  "used-tokens",
  "total-input-tokens",
  "weekly-limit",
  "weekly-reset",
  "last-response-clock",
  "context-used",
  "fast-mode",
]
```

With compact formatting, `0/0` shows running and total open subagents.
`3+2w/8` means three are working and two are waiting out of eight open
subagents. The weekly percentage shows remaining usage, `ctx` marks context
used, and `↻` and `⏱` mark the local reset and last response times in 24-hour
format. An unlabelled token count shows non-cached input plus output, and `in`
marks total input tokens.

### Identifying Shake feature support

Run `codex-shake --version` to see both the upstream
Codex version and the Shake feature version and exact fork release tag. `-V`
continues to show only the upstream Codex version. The release tag is the
exact feature identity; the Shake version marks milestones:

- `0.4.0` (2026-10-18) adds, on top of `0.3.0`:
  - [Typed subagent reports](#typed-subagent-reports): subagents report only
    `blocked`, `answer`, or `final`; `task` agents close after their final
    report; long subagent turns get a wrap-up reminder.
  - Ancestor-only wakes: only a parent, grandparent, or root starts a
    subagent's turn, and `spawn_agent` starts children without parent history
    by default (see [wake mode](#wake-mode-for-multi-agent-orchestrators)).
  - Wake mode at every depth and for `codex-shake exec` roots, which drain the
    whole agent tree before exiting.
  - [Automatic process and cell completion](#automatic-process-and-cell-completion)
    for background commands and Code Mode scripts, replacing polling.
  - [`/subagents`](#monitoring-subagents) status, previews, context sizes, and a
    close that really ends the agent and its descendants.
  - Enforced subagent context caps, subagents on a
    [different model provider](#subagents-on-a-different-model-provider), and
    [automatic goal continuation](#automatic-goal-continuation) guards.
  - [Statusline items](#statusline-items) for weekly reset and last response,
    [hooks for control-tool waits](#hooks-observe-control-tool-waits), local
    [builds from a commit](#building-codex-shake-from-a-commit), and Windows
    development packages.
- `0.3.0` (2026-09-26) introduced event-driven wakeups for interactive CLI and
  app-server MultiAgentV2 roots. It is the honorary bump that recognizes the
  unpublished `0.2` milestone: subagent shaking and compaction plus
  intra-turn shaking.

Older binaries do not recognize the `agent_polling` string setting.

### Wake mode for multi-agent orchestrators

Wake mode lets an orchestrator delegate work and spend no requests while it
waits: each child report starts a new turn on its parent. MultiAgentV2 is enabled
by default, and `agent_polling` defaults to `"disabled"`, so interactive CLI
and app-server roots use wake mode without extra configuration. A V2 child
created with `ThreadSpawn` also wakes when its own children report, at any
depth, including when it was spawned under an Exec root. A `codex exec` root
wakes too: it ends its turn while children work, each child report starts its
next turn, and exec stays open until the whole agent tree is idle. Exec then
prints the last completed root turn's answer and exits 1 if any root turn failed
or was interrupted; `--json` emits a `turn.started` event per root turn,
followed by `turn.completed`, or `turn.failed` for a failed turn. The first
Ctrl-C interrupts the running root turn; a Ctrl-C between turns, or a second
one, stops waiting and exits 1.

To keep polling throughout the agent tree, set:

```toml
[features.multi_agent_v2]
agent_polling = "enabled"
```

or for a single run, `codex-shake -c 'features.multi_agent_v2.agent_polling="enabled"'`.
This also turns off the `codex exec` drain: the exec root polls with `wait_agent`
and exec exits after one root turn. With polling enabled, `wait_agent` without
`timeout_ms` waits up to 300 seconds in `codex exec` and in subagents
(interactive sessions keep 30 seconds), returns as soon as an agent reports, and
returns at once when no child is running; a configured `default_wait_timeout_ms`
applies everywhere. In the default wake mode agents have no `wait_agent`, so this
default does not apply. Polling agents keep reports and messages across Esc: the
next turn takes them, and an interrupted `followup_task` waits for the next
explicit follow-up rather than restarting on its own. A report to an evicted
parent reloads that parent while the Codex process runs.

Esc pauses automatic wakeups and holds child results arriving at the root; the TUI
shows "N child results queued — delivered with your next message". A child
with unfinished delegated work waits without reporting completion, then
resumes when a descendant reports. `send_message` only queues a message;
`followup_task` resumes a waiting child. Only an ancestor (parent, grandparent,
or root) can start a turn in an agent: `followup_task` from a sibling, cousin,
or descendant is refused, and their `send_message` mail waits for the
recipient's next turn, even in a durable sleep. Set `sibling_wake = true` under
`[features.multi_agent_v2]` to let any agent wake another. An interrupted child
attempt reports its interruption to the parent; automatic wakeups stay paused
until an explicit follow-up. While paused, a `send_message` from an ancestor or
descendant still wakes an agent in a durable sleep, and that turn leaves held
child results for the next message.
When an automatic turn fails to start, its accepted messages stay queued and no
turn starts automatically, durable sleep included, until an explicit follow-up
or user turn.

Wake-mode agents keep `clock.curr_time`, while `clock.sleep` and
`collaboration.wait_agent` are omitted. Code Mode's `wait` is replaced by
`exec_terminate`, because a running script's result is delivered
automatically; see
[automatic process and cell completion](#automatic-process-and-cell-completion). Set
`agent_polling = "enabled"` to keep polling tools throughout the tree.
Pending reports are retried when capacity frees, and evicted agents can reload
while the Codex process stays running; delivery across a process restart is
not guaranteed.

For the separate Shake and compaction cap on child context, see [subagent
context reduction](codex-rs/docs/shake.md#subagents). See the [nested wake
release notes](releases/2026-10-02-nested-wake-mode.md) for behavior and
boundaries, and the [original root wake rollout](releases/2026-09-26-wake-mode.md)
for its measurements.

### Automatic process and cell completion

The [wait-for guide](docs/wait-for.md) explains how to wait for builds and
CI checks and estimates how many model requests that could avoid in five days.

Commands and Code Mode scripts are finite tasks by default. `codex exec` keeps
draining while they run and while an automatic result awaits acceptance by the
agent. For a persistent process, declare `exec_command({cmd: "...",
work_kind: "service"})`. A persistent Code Mode script uses a first-line
`// @exec: {"work_kind":"service"}` directive. Both also accept `"task"`
explicitly. A service stays owned by its session, but does not keep exec's drain
open; closing the session stops it. A one-shot command cannot declare a service.
TTY allocation alone does not declare a service.

Service declarations apply to the individual command or script. Commands
launched by a service script still default to finite tasks unless they declare
themselves services. A service's terminal diagnostic uses the same bounded
completion path and originating assignment as other results. It cannot reopen a
closed agent or inject into a newer assignment; retained root diagnostics can
be recovered by an explicit user turn.

When a background command started with `exec_command` or a Code Mode `exec`
script is still running at the end of its tool call, its result is delivered
to the agent automatically once it finishes. An idle agent wakes with a new
turn; a busy one receives the result with its next model request. The model
does not poll:

- Code Mode exposes `exec_terminate({cell_id})` instead of `wait`. Call it to
  stop a script you no longer need; it returns the output so far, and no
  automatic result follows. If the script already finished, it reports that
  the result was delivered automatically.
- An empty `write_stdin` from the model to a running non-TTY session returns
  "session N is running; its exit status and output tail will be delivered
  automatically." Writing input still works, and so do empty polls of
  interactive TTY sessions, which get no automatic delivery. A Code Mode script
  can still poll its own sessions with `tools.write_stdin`.

Each result is a single bounded message: a header with the call, the
`kind=process` or `kind=cell` producer, its status (`exited(N)`, `completed`,
`error`, `cancelled`, `timedOut`), and `truncated=<bytes>`, followed by the
output's tail. Service results also identify `work_kind=service`. The whole
message, including the tail and its metadata, is at most 768 tokens and 3072
bytes; `truncated` counts the tail bytes omitted. Write large results to a file or `store()` them for a later `exec`. A
script's images and audio are not delivered; the message notes how many were
omitted.

Esc pauses automatic delivery at the root: results that arrive afterwards are
held for your next message, like child reports in
[wake mode](#wake-mode-for-multi-agent-orchestrators). Interrupting a turn
reports its running scripts as `cancelled`.

The root agent and wake-mode subagents get automatic delivery without polling
tools. Subagents with `agent_polling = "enabled"` keep `wait` and empty polls.
Code Mode keeps `wait` when its host cannot report that a script finished.

To keep `wait` and empty `write_stdin` polls while still delivering results
automatically, add this to `~/.codex/config.toml`:

```toml
[features.async_process_completion]
polling_tools = "keep"
```

To turn automatic delivery off entirely and restore polling:

```toml
[features]
async_process_completion = false
```

### Typed subagent reports

A MultiAgentV2 subagent reports to its parent and other ancestors only through
its `report_to_parent` tool, for one of three reasons. The tool is a plain
top-level function: the server accepts only its own tools in the reserved
`collaboration` namespace.

- `blocked`: it hit something unexpected and needs instructions. Its turn ends,
  the parent receives a `BLOCKED` report, and a `followup_task` resumes it.
- `answer`: it replies to a question an ancestor sent it with `send_message`.
  Each such message allows one answer; without one the call is refused. The
  answer reaches a running ancestor at its next step and wakes an idle one.
- `final`: it is done. Its turn ends and the parent receives the result as a
  `FINAL_ANSWER`, exactly as when a turn ends without `report_to_parent`.

A subagent's `send_message` or `followup_task` to an ancestor is refused;
sibling, cousin, and descendant messaging is unchanged. An agent's lifetime
comes from its agent type (`[agents.<name>] lifetime = "persistent"` or
`lifetime` in the role file) and defaults to `task`; `spawn_agent` has no
`lifetime` parameter because the server requires reserved collaboration tools
to keep their upstream parameters. A `task` agent is closed after its final report reaches the
parent, so later messages to it are refused and new work goes to a fresh agent.
A `persistent` agent stays idle and resumable. Lifetimes are kept in memory, so
an agent restored from disk after a restart is never closed automatically. A
subagent turn that reaches 150 model calls is told once to finish the current
step and report.

```toml
[features.multi_agent_v2]
typed_reports = false           # free-form reports, finished agents stay resumable
wrap_up_after_model_calls = 0   # no wrap-up reminder (default 150)
```

### Closing subagents

A MultiAgentV2 agent closes its descendants with the top-level `close_agents`
tool: pass task names or paths, or `["idle"]` for every idle descendant whose
own descendants are idle too. Closing works on unloaded agents, marks their
spawn edges closed, and stops anything still running in the closed subtrees.
`list_agents` lists every open agent, including idle ones whose runtime was
unloaded (status `"unloaded"`). Its `pending_work` summary lists finite jobs whose
results have not been accepted yet; `null` means that state could not be read.
`["idle"]` preserves owners of finite jobs, including finished results awaiting
delivery, and their ancestors. Persistent services do not count as finite work. The tool lives outside the reserved
`collaboration` namespace, which the server keeps to its own tools.

```toml
[features.multi_agent_v2]
close_agents_tool = false       # hide close_agents
```

### Monitoring subagents

Run `/subagents` to monitor child runs. Each row shows whether a child is mid-turn, waiting on finite work, idle, closed, or in error, along with its latest reported context tokens against the model window when available. Idle children also show a short preview of their latest final response. Closed means the agent tree closed the child; an idle child whose runtime was unloaded to free a slot stays open and idle, the same as `list_agents` reports it.

Press `1`–`9` to select a numbered row (`1` is Main), or use arrows and Enter. Press `/` to search names, paths, or IDs; Esc clears search before closing the picker. Ctrl+U clears the query while keeping search active (Cmd+Delete in Ghostty on macOS). Press `X` to close the selected child and its descendants: they leave the status-bar count and `list_agents`, and later messages to them are refused; the picker keeps the same row selected, clamped to the last remaining row. Press `c` to close every idle child the same way, skipping any child with a mid-turn, starting, or waiting descendant.

The status-bar count includes both working children and children waiting on finite jobs, counting each child once. Pending job details update when work finishes or its result is accepted. Supply an optional `title` to `exec_command`, or `// @exec: {"title": "Wait for CI"}` for a JavaScript cell, to give the job a short display label.

Press `q` outside search to hide inactive rows locally. Children awaiting their first turn or owning finite work stay visible. Both `q` and `c` preserve children whose pending-work state is still being checked or could not be read. A hidden row returns when its child starts running or its parent contacts it, even while the parent's transcript is hidden. Parent contact alone leaves the child's running or closed status unchanged. These updates happen when notifications arrive; switching transcripts or replaying history preserves later local dismissals.

With an empty prompt and no popup or overlay, Option/Alt+Left and Option/Alt+Right switch to the previous or next visible agent, including Main. Terminals that send Alt+b/f for these keys are supported, including macOS terminals connected over SSH; with text in the prompt, the keys retain word editing.

### Subagents on a different model provider

An agent role can point its children at a different model provider than the
one the parent session is using. The root config declares the provider under
`[model_providers.<id>]` (self-hosted or otherwise), and the role's
`config_file` sets `model_provider = "<id>"` plus `model`:

```toml
# ~/.codex/config.toml (root)

[model_providers.self_hosted]
name = "Self-hosted vLLM"
base_url = "https://vllm.internal.example.com/v1"
wire_api = "responses"
env_key = "SELF_HOSTED_API_KEY"
requires_openai_auth = false

[agents.local]
config_file = "agents/local.toml"
```

```toml
# ~/.codex/agents/local.toml

model_provider = "self_hosted"
model = "my-org/local-coder-7b"
model_context_window = 32000
```

`spawn_agent(agent_type="local")` then runs that child against `self_hosted`,
while the parent keeps its own ChatGPT login and provider.

A role may only reference a provider id already defined in the root config's
`[model_providers]`; it cannot define a new `[model_providers.*]` table
inline. If a role names an id that isn't declared at the root, `spawn_agent`
fails with a clear error naming the role and the missing provider.
`wire_api = "responses"` is required for any provider a role targets; Chat
Completions is removed from this fork.

Model names for an alternate provider aren't checked against a live catalog,
so a role that switches providers should declare `model_context_window` (and
optionally `model_auto_compact_token_limit`) so context tracking still works.
Auth for the alternate provider follows its own `env_key` or `auth` setting,
independent of the parent's ChatGPT login. See the
[release notes](releases/2026-09-26-subagent-provider.md) for resolution
rules and current limitations.
A provider-switching role cannot fork the parent's history; spawn it with
`fork_turns = "none"` (the default).

### Subagents in a subdirectory

An agent role can run its children in a subdirectory of the spawning agent's
working directory, so a project can keep "experts" in subdirectories, each
with its own `AGENTS.md`, `.codex/config.toml`, hooks, rules, and MCP servers:

```toml
# <project>/.codex/config.toml (or ~/.codex/config.toml)

[agents.pricing]
description = "Pricing expert. Ask it anything about pricing rules."
cwd = "experts/pricing"
```

`spawn_agent(agent_type="pricing")` then starts the child as if Codex had
been started in `experts/pricing`: its shell and file tools run there, it
reads that directory's `AGENTS.md`, and it loads the `.codex` layers between
that directory and its project root on top of the parent's project layers
(which stay even if the subdirectory is its own repository). A role file can
set `cwd` too.

- `cwd` is relative to the spawning agent's cwd and must be an existing
  directory inside it; `..`, absolute paths, and symlinks that escape are
  rejected. Symlinks inside the parent's cwd are resolved, while the child's
  path keeps the parent's spelling of its own cwd so it stays inside the
  parent's workspace roots.
- Settings the subdirectory's own `.codex` layers set (model, reasoning
  effort and summary, verbosity, personality, developer instructions, MCP
  servers, AGENTS.md limits) win over the parent's; anything they leave unset
  is inherited. Explicit `spawn_agent` `model` and `reasoning_effort`
  arguments, then the role's `config_file`, still win over the directory.
  Feature flags from the directory can only switch capabilities off, and
  `profile`/`[profiles.*]` are ignored in project config as usual.
- The parent's authority is a ceiling the directory can tighten but never
  loosen:
  - approval policy: a directory value applies only if it opens no approval
    path the parent lacks (for a `granular` parent, every category must stay
    as strict); permissions are intersected with the parent's;
  - command rules: the child follows the parent's live rules, so "don't ask
    again" approvals made in either agent reach both, and the directory adds
    only its `prompt` and `forbidden` rules; its `allow` rules are ignored;
  - the directory's own layers cannot grant approval authority:
    `approvals_reviewer` is dropped and any `approve` tool approval mode for
    MCP servers or `[apps]` becomes `auto`, including after an MCP or config
    refresh. Its MCP servers still run, and each call goes through the child's
    approval policy and sandbox;
  - hooks from the directory follow the normal per-hook trust review.
  Anything ignored is reported in the `spawn_agent` result's `warnings`.
- Normal project trust applies. If the project is untrusted, the
  subdirectory's layers stay disabled, the child keeps the parent's settings,
  and `warnings` says which layers were skipped.
- The child's thread records its directory, so a cold reload or a resume
  after restart puts it back there with the same settings and order. If that
  directory no longer exists, the resume fails rather than falling back to
  the parent's settings.
- `cwd` applies wherever the role is applied: typed spawns and untyped
  spawns that use the default role, but not full-history forks without
  `agent_type`. Roles without `cwd` behave exactly as before. `spawn_agent`
  itself has no `cwd` argument: it lives in the reserved `collaboration` tool
  namespace, whose parameters must match upstream.

### Automatic goal continuation

When Goals is enabled, the host checks admitted automatic goal turns for empty
output, short literal waiting messages, and repeated action/result digests.
The default `defer` mode holds continuation after two consecutive suspicious
turns. Repeated actions first establish a baseline, so that pattern needs three
turns. A hold persists across restart and keeps the goal Active; descendants and
budget accounting continue.

New user input, explicit goal activation, a changed objective, or a newly accepted
agent result can recover a hold. Plain turn starts, maintenance, and generic
process/cell completion do not release it. This does not add a process-completion
wake mechanism.

Tune policy in `~/.codex/config.toml`:

```toml
[goals]
continuation_guard_mode = "defer" # off, observe, or defer
stall_after_no_progress_turns = 2
stall_waiting_text_max_chars = 512 # positive; at most 512 normalized Unicode characters
stall_unlinked_timer_recognition = true # fixed literal-timer grammar; no script evaluation
# stall_waiting_prefixes = ["waiting", "awaiting"] # replaces the packaged vocabulary
```

Waiting prefixes apply to final and commentary messages. Unset uses the versioned
[packaged profile](codex-rs/ext/goal/config/continuation-defaults.v1.json); `[]`
disables the prefix rule. Replacements allow at most 32 nonblank literals, each
at most 64 Unicode characters as written. Matching lowercases, collapses
whitespace, and normalizes curly apostrophes. Invalid packaged policy disables
stall assessment and retains the legacy empty-response guard; it has no duplicate
Rust vocabulary fallback.

Settings are frozen when a new runtime starts or resumes. Restart and resume to
apply edits. `observe` warns without holding; `off` skips assessment. Both retain
the legacy three-empty-response Blocked guard, and loading either releases only
detector holds, preserving fork deferrals. Disabling literal-timer recognition
leaves unlinked Code Mode cells Unknown.

Each new runtime treats prior suspicion history as Unknown because older binaries
may have done unobserved work. Pre-threshold streaks restart; persisted holds and
accepted-result ID deduplication remain until authorized recovery. Deduplication
retains the 32 most recent accepted identities. Loading changed guard settings
invalidates compatible prior detector history and releases detector holds,
including when the new mode remains `defer`; fork deferrals remain separate.

This is a conservative heuristic, not a proof of progress. Short prefix matches
can hold productive messages, and changing outputs can hide a stall. Unknown or
incomplete observations break suspicion. Hard resource caps remain fixed (256
calls, 512-byte IDs, 256-byte tool names, and 4096-byte persisted state). Calibration
used two bad windows from one incident family, with no independent-family
validation; manual controls were Unknown and one exceeded the call cap. The
automatic returned-results control did not hold. Tune with the same effective
profile in live execution and replay rather than assuming general accuracy.

### Hooks observe control-tool waits

`PreToolUse` hooks also receive Code Mode `exec` cells, Code Mode
`exec_terminate` and `wait`, and unified exec `write_stdin`, including empty
polls. These events carry
`"observational": true`: hooks run and their `additionalContext` reaches the
model, but deny, exit code 2, and `updatedInput` are ignored, so the call runs
with its original input and result. Observational hooks run only when a hook
matches, and they get 1 second before they are stopped. `tool_use_id` is the control call's own
call id, which matches its output in the rollout. Payloads carry only bounded
metadata:

| `tool_name` | `tool_input` |
|---|---|
| `write_stdin` | `session_id`, `stdin_empty`, `stdin_bytes`, `yield_time_ms`, optional `max_output_tokens`, `exec_call_id` (the originating `exec_command` call), and `"chars": ""` only for empty polls. Stdin text is never sent. |
| `exec_terminate` | `cell_id`. |
| `wait` | `cell_id`, `yield_time_ms`, `terminate`, optional `max_tokens`. Only with `polling_tools = "keep"`, `async_process_completion = false`, or a polling subagent. |
| `exec` | `source_bytes`, `source_sha1`, and optional pragma `yield_time_ms`/`max_output_tokens`. Source text is never sent. |

The command a `write_stdin` call continues keeps its single `Bash`
`PostToolUse`. To stop these events, add this to `~/.codex/config.toml`:

```toml
[features]
control_tool_hook_observation = false
```

### Installing upstream Codex CLI

OpenAI also offers [IDE integrations](https://developers.openai.com/codex/ide),
the [Codex desktop app](https://chatgpt.com/codex?app-landing-page=true),
and [Codex Web](https://chatgpt.com/codex).

The official OpenAI release installs as `codex`.

Run the following on Mac or Linux to install Codex CLI:

```shell
curl -fsSL https://chatgpt.com/codex/install.sh | sh
```

Run the following on Windows to install Codex CLI:

```shell
powershell -ExecutionPolicy ByPass -c "irm https://chatgpt.com/codex/install.ps1 | iex"
```

The standalone installers download from `https://releases.openai.com/codex` by default and fall back to GitHub Releases if a metadata or asset download is unavailable. To force GitHub Releases, set `CODEX_INSTALLER_USE_RELEASES_OPENAI_COM` to `false` (`0` and `no` are also accepted):

```shell
curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_INSTALLER_USE_RELEASES_OPENAI_COM=false sh
```

```powershell
$env:CODEX_INSTALLER_USE_RELEASES_OPENAI_COM='false'; irm https://chatgpt.com/codex/install.ps1 | iex
```

Codex CLI can also be installed via the following package managers:

```shell
# Install using npm
npm install -g @openai/codex
```

```shell
# Install using Homebrew
brew install --cask codex
```

Then simply run `codex` to get started.

<details>
<summary>You can also go to the <a href="https://github.com/openai/codex/releases/latest">latest GitHub Release</a> and download the appropriate binary for your platform.</summary>

Each GitHub Release contains many executables, but in practice, you likely want one of these:

- macOS
  - Apple Silicon/arm64: `codex-aarch64-apple-darwin.tar.gz`
  - x86_64 (older Mac hardware): `codex-x86_64-apple-darwin.tar.gz`
- Linux
  - x86_64: `codex-x86_64-unknown-linux-musl.tar.gz`
  - arm64: `codex-aarch64-unknown-linux-musl.tar.gz`

Each archive contains a single entry with the platform baked into the name (e.g., `codex-x86_64-unknown-linux-musl`), so you likely want to rename it to `codex` after extracting it.

</details>

### Using Codex with your ChatGPT plan

Run `codex-shake` (or `codex` for the upstream CLI) and select **Sign in with ChatGPT**. We recommend signing into your ChatGPT account to use Codex as part of your Plus, Pro, Business, Edu, or Enterprise plan. [Learn more about what's included in your ChatGPT plan](https://help.openai.com/en/articles/11369540-codex-in-chatgpt).

You can also use Codex with an API key, but this requires [additional setup](https://developers.openai.com/codex/auth#sign-in-with-an-api-key).

## Maintainer notes

The maintainer's local build workflow (`codex-update`, `codex-official`, and a
`codex` command that launches a local build) is described in
[Maintainer-local build](./docs/maintainer-local-build.md). Using codex-shake
requires none of it.

## Docs

- [**Codex Documentation**](https://developers.openai.com/codex)
- [**Contributing**](./docs/contributing.md)
- [**Installing & building**](./docs/install.md)
- [**Open source fund**](./docs/open-source-fund.md)

This repository is licensed under the [Apache-2.0 License](LICENSE).
