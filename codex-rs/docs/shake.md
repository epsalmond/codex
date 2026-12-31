# Shake — surgical context reduction

`shake` reduces a thread's live context by removing heavy content *mechanically*,
without asking a model to summarize. It is a fork-local feature (not upstream),
so this file is its reference documentation.

(Naming note: this doc is about the context-reduction feature above, not the
`codex-shake` binary name the fork installs itself as — see "Updating" below
for that.)

## Updating

The fork binary (`codex-shake`, installed by `install.sh` at the repo root)
embeds the release tag it was built from. When a newer `local-features-v*`
release is published to
[epsalmond/codex releases](https://github.com/epsalmond/codex/releases), the
TUI's normal update-check machinery (`tui/src/updates.rs`) notices it the same
way it notices upstream Codex releases, and offers the fork's own reinstall
command instead of npm/brew/etc. Run `codex-shake update` to check on demand
(bypassing the cache) and print the current/latest tags; add `--yes`/`-y` to
run the install command immediately.

Implementation:

| Area | Path |
| --- | --- |
| Pure transform (region detection, in-place mutation) | `codex-rs/core/src/shake.rs` |
| Read-only measurement (`/shake` preview, auto-shake decision input) | `codex-rs/core/src/shake/preview.rs` |
| Placeholder text / already-shaken marker | `codex-rs/core/src/shake/recovery.rs` |
| Protected-tool allowlist (outputs shake never elides) | `codex-rs/core/src/shake/protection.rs` |
| Auto-shake decision layer (pure, unit-tested) | `codex-rs/core/src/shake/auto.rs` |
| Artifact store (`save`, the savable-in size cap) | `codex-rs/core/src/artifacts.rs` |
| Orchestration (persist, re-account, announce) | `codex-rs/core/src/session/handlers.rs` (`shake`, `apply_shake`) |
| Auto-shake trigger | `codex-rs/core/src/session/turn.rs` (`maybe_run_auto_shake`) |
| Idle clock behind the cold-resume trigger | `codex-rs/core/src/session/prompt_cache_clock.rs` |

## Modes

| Mode | What it removes | Recoverable? |
| --- | --- | --- |
| `elide` | Whole tool-call outputs and large fenced/XML blocks in message text, replaced by short placeholders | **Yes, via the filesystem** — each region is saved to a per-thread file first, and the placeholder names that file's absolute on-disk path, so the model can search it directly with a shell tool |
| `images` | Image blocks | No — content is discarded |
| `thinking` | Reasoning items | No — content is discarded |

The exact placeholder text (`shake/recovery.rs`, `recovery_placeholder`) is:

```
[shaken ~{tokens} tokens from {label}. original: {abs_path}]
```

`{abs_path}` is the absolute on-disk path from `ArtifactStore::save`
(`$CODEX_HOME/artifacts/<thread-id>/<uuid>.<label>.log`), resolved once when
the store is constructed (`ArtifactStore::for_thread` canonicalizes its root
after creating it), so the path is absolute and symlink-free even if
`CODEX_HOME` was set relative.

There is no tool that reads an artifact back, on purpose. A census of 346
local oh-my-pi sessions and 9 shake-bench runs found zero read-backs after a
shake; no shipped model, config key, flag, or app-server parameter can disable
the shell tool anyway (Guardian's `Disabled` model-capability variant exists
only for the `/models` wire schema, upstream 903b7774bc, and is otherwise
unreachable); and every sandbox mode already gives the model read access to
the artifact directory — the Linux landlock sandbox grants read-only access
from `/` (`linux-sandbox/src/landlock.rs:148`), and the seatbelt read-only
profile allows broad file reads. A dedicated recovery tool would only
duplicate what `grep`/`awk`/`sed` already do for free, with none of a shell
tool's ability to extract just the part the model actually needs.

A recent tail is always protected so shake cannot strip the tool outputs the
agent is currently working from. The protected size depends on how the shake
was triggered: manual `/shake` protects `MANUAL_PROTECT_TOKENS` (4,000 tokens,
matching oh-my-pi's aggressive/manual preset), while automatic shake protects
the much larger `AUTO_PROTECT_TOKENS` (16,000 tokens, matching oh-my-pi's
default automatic preset) since it runs unattended and must not risk
stripping content the agent is actively relying on. Only blocks above
`FENCE_MIN_TOKENS` (400) are eligible.

## Protected tools

Some tool outputs are never elided, however large or old they are, and whether
the shake was manual or automatic. `shake/protection.rs` holds the allowlist
(`PROTECTED_TOOLS`), matched on the tool *identity* of the call that produced
the output:

| Tool | Why it is protected |
| --- | --- |
| `skills.read` | Skill content is loaded deliberately and is what the agent is working from. |
| `skills.list` | Same: the skill catalog the agent is choosing from. |

This mirrors oh-my-pi's `protectedTools` matcher list
(`packages/agent/src/compaction/tool-protection.ts`), which is checked *before*
elision in both its default (automatic) and aggressive (manual) presets —
`"skill"` and `isSkillReadToolResult` (a `read` of a `skill://` path). The
fork's `skills` namespace is the equivalent of omp's `skill` tool plus its
`skill://` read matcher. (management-plane#990 previously also protected the
fork's `read_artifact` tool here; that tool is gone — see "Modes" above.)

A tool output carries no tool name on the wire —
`ResponseInputItem::FunctionCallOutput` has no `name` field, and the conversion
into `ResponseItem::FunctionCallOutput` sets `name: None` — so protection pairs
each output with its `call_id`'s `FunctionCall` / `CustomToolCall` to recover
the name. An output that *does* carry its own name (a replayed rollout, say) is
honored directly.

Protection is separate from, and additional to, the marker-based guard in
`shake/recovery.rs`, which stops *re*-eliding text that already carries a
`[shaken …]` marker. The allowlist stops the *first* elision of a protected
tool's output, which the marker guard cannot see.

Because `/shake`'s preview runs the real transformation on a copy
(`estimate_shake`), protected outputs are excluded from the preview's counts and
token estimate automatically — the confirmation prompt never promises savings a
shake cannot deliver.

`elide` requires a **persistent thread**: artifacts are files under
`$CODEX_HOME/artifacts/<thread-id>/`, and an ephemeral thread has nowhere durable
to put them. On an ephemeral thread, `elide` leaves history unchanged and reports
why.

## Artifact size cap

`MAX_ARTIFACT_BYTES` (8 MiB) bounds what a shake may put *into* an artifact. A
region larger than this is not savable, so shake leaves it in place rather than
promising a recovery it cannot deliver. Checked by `ArtifactStore::save`, and
mirrored by `preview.rs` so the preview's counts match what a confirmed shake
would do.

## Manual `/shake`

Usage: `/shake [elide|images|thinking|help]`. Bare `/shake` defaults to
`elide`; `/shake help` (also `-h`, `--help`, `?`) prints the mode list without
touching history.

`/shake` previews first: it runs the real transformation on a copy, reports
estimated tokens before/after and what would be affected, writes nothing, and
makes no model request. Confirmation is checked against a fingerprint of the
exact history that was measured, so a stale confirmation is rejected.

`/shake` refuses while a turn is in progress, because a running task may hold a
`StepContext` snapshot of the history that the rewrite would invalidate.

## Persistence

Codex's thread store is append-only, so the pre-shake rollout bytes cannot be
rewritten. Shake instead writes a `CompactedItem` carrying the post-shake
replacement history — the only fixpoint the resume reader already knows how to
replay — and starts a fresh auto-compaction window, exactly like a manual
`/compact`. See `Session::replace_history_and_persist_after_shake`.

## Auto-shake

Auto-shake runs `elide` automatically at the pre-sampling point in `run_turn`,
the same place auto-compaction decides. The intent is that a cheap surgical
reduction removes the *need* to compact; auto-compaction stays the fallback and
still fires when auto-shake is disabled, impossible, or would not free enough.

### At a glance

- **What triggers it:** active context reaching the model family's threshold
  (`160000` tokens for gpt-5.6, `40%` of the window for gpt-6-astra, `60%`
  otherwise), a prompt cache that has expired since the last request (cold
  resume), or, after a plain automatic pass, context still above the threshold
  (escalation). It runs only on persistent threads, and only when the preview
  frees at least `min_elidable_percent` of the context and `min_savings_tokens`.
- **Where recoverable content goes:** each elided region is saved under
  `$CODEX_HOME/artifacts/<thread-id>/`, and its placeholder names that file.
- **How it shows up:** the TUI renders the result as an info line such as
  `Auto-shake: Shook 24 tool outputs (~100000 tokens freed).`, with
  `(cold resume)` or `(escalated)` after `Auto-shake` for those passes. It is
  not a warning; nothing needs attention.
- **How to opt out:** set `threshold = "off"` per family, for example
  `[auto_shake.models."gpt-5.6"] threshold = "off"`. A global
  `[auto_shake] threshold = "off"` disables only families that inherit the
  global value; gpt-5.6 and gpt-6-astra keep their built-in thresholds until
  their own family entry is set to `"off"`. `cold_resume = false` disables
  only the prompt-cache-expiry trigger. See "Configuration" below.

### Decision sequence

1. Resolve the effective settings for the turn's model slug (precedence below).
2. If disabled for that model, stop.
3. If the thread is ephemeral, stop — `elide` needs artifact recovery.
4. If the resolved threshold is a **percent** and the model has no resolved
   context window, stop (no window to compare a percent against). An
   **absolute** (token-count) threshold has no such requirement and skips this
   step.
5. Compute the effective threshold:
   - percent threshold: that percent of the model's **resolved** context
     window;
   - absolute threshold: the configured token count, or `min(configured,
     resolved context window)` when a window is known — so a misconfigured
     absolute value above the window still fires rather than silently never
     triggering.
   For subagents, the result is then capped by `[subagent_context_reduction]`
   (see "Subagents" below).
   If active context tokens `<` the effective threshold, stop.
6. Run the read-only preview. If it would free `<` `min_elidable_percent`% of the
   measured context, stop. This is the anti-thrash guard: a shake that frees
   little is not worth the guaranteed prompt-cache miss, and repeating it every
   turn would be pure loss.
7. If the preview's freed-token estimate is below the absolute
   `min_savings_tokens` floor, stop — a secondary check alongside step 6 that
   catches the case where a shake clears the threshold but still frees a
   trivial number of tokens (small context windows).
8. Otherwise shake.

Steps 4–5 are the *threshold* triggers. When they decline, one further trigger
is consulted before giving up — the cold-resume (prompt-cache-expiry) check
described below, which ignores the threshold entirely but keeps steps 6 and 7.

A percent threshold is measured against `ModelInfo::resolved_context_window()`
— which already reflects a `model_context_window` config override — not the
95% "effective" slice and not the 90% auto-compaction limit. With the default
60%, auto-shake fires well before either compaction trigger.

### Why gpt-5.6 defaults to an absolute token count

gpt-5.6 models pay a long-context penalty above **272,000 input tokens**. A
percent-of-window threshold is fine when the window is close to that number,
but it breaks down on a large configured window: at an 872k window (as some
users run), 60% of the window is over 500k tokens — well past the 272k penalty
line, and likely past the point where auto-compaction (90% of the window) has
already fired. In other words, a percent threshold scales *up* with the
window, but the penalty line does not move.

gpt-5.6's built-in default is therefore an **absolute** threshold of
**160,000 tokens**, regardless of the configured window:

- it is about 60% of the *old* 272k default window, so behavior is unchanged
  for anyone still on that default window size;
- it is comfortably below the 272k penalty line, so the first shake lands
  before the penalty band rather than inside or after it;
- it is well below the 80% compaction point of a 272k window, so auto-shake
  still gets a chance to run before auto-compaction would.

Because it is absolute, this threshold fires at the same point in a session
regardless of how large the configured context window is.

### Escalation

A single elide pass is not always enough: `AUTO_PROTECT_TOKENS`'s large
protected tail (16,000 tokens) can leave the thread above the auto-shake
threshold even after removing everything eligible. When that happens —
whether the first pass applied, or was skipped at step 6 or 7 above
(`below_min_elidable_share` or `below_min_savings`) — `maybe_run_auto_shake`
runs one more pass with oh-my-pi's aggressive settings before falling through
to compaction:

- protect window: `MANUAL_PROTECT_TOKENS` (4,000 tokens) instead of
  `AUTO_PROTECT_TOKENS`, so more of the recent tail becomes eligible;
- `min_savings_tokens`: halved from the resolved setting (still subject to the
  same `min_elidable_percent`).

"Still above the auto-shake threshold" is re-checked with the exact same
`AutoShakeConfig::decide` call as the first pass, against the token count after
the first pass (the real recomputed total if it shook; the original reading if
it didn't) — so escalation uses the identical enabled / persistent-thread /
context-window / threshold logic, just evaluated a second time. At most one
escalated pass runs per pre-sampling point; only after it (or its skip) does
`run_pre_sampling_compact` re-check `token_limit_reached` and fall through to
`run_inline_compact`. There is no separate config for this: escalation is on
whenever `auto_shake` is on for the model. See management-plane#988; the
one-tier-then-fallback shape mirrors oh-my-pi PR #9705's proposed escalation
(open/unmerged upstream at the time this landed).

### Cold resume (prompt-cache expiry)

A shake's only real cost is the prompt-cache miss it forces: shake-bench
(2026-09-12) measured that a shake on a *warm* thread costs one uncached
request of survivor size. But once a thread has sat idle longer than the
provider's prompt-cache TTL, that rebuild is already owed — the next request
re-sends the whole prompt uncached whether or not anything was shaken. A shake
there is free relative to not shaking, and makes every later request cheaper.

So when neither threshold fires, `maybe_run_auto_shake` consults
one more trigger: has this thread been idle longer than its provider's
prompt-cache TTL? If so it runs a single pass with
`ShakeTrigger::AutomaticColdResume` — the same large `AUTO_PROTECT_TOKENS`
protect window as the plain automatic pass, and the same
`min_elidable_percent` / `min_savings_tokens` conditions, so a thread with
little to remove still skips. Escalation is a no-op after a cold-resume pass:
the escalation re-check is the same `decide` call that just declined on
threshold grounds, so it declines again, and only compaction follows.

The trigger fires **at most once per idle window**, deduped on the
last-request timestamp itself (see below): a second pre-sampling check that
happens without an intervening sampling request sees the same timestamp and
skips with `cold_resume_already_decided`.

#### The TTL table

TTLs are keyed on the **model-provider id** — the `model_providers` key, i.e.
the ids from `codex_model_provider_info::built_in_model_providers` — not on
the wire API. Every provider the fork ships (`openai`, `amazon-bedrock`,
`amazon-bedrock-runtime`, `ollama`, `lmstudio`) speaks `WireApi::Responses`;
the fork has no `anthropic-messages` or chat-completions transport, so
oh-my-pi's wire-API-keyed table does not transfer.

| Provider id | TTL | Why |
| --- | --- | --- |
| `openai` | **1 hour** | The provider the fork actually talks to, covering both the ChatGPT/Codex backend (`chatgpt.com/backend-api/codex`) and the plain OpenAI Responses endpoint. Its prompt cache holds for about an hour. |
| anything else | **5 minutes** | Generic fallback (`DEFAULT_CACHE_TTL_SECS`), including the Bedrock and local-server providers. Raise it per provider if you know better. |

Both are overridable — globally with `auto_shake.cache_ttl`, or per provider
with `[auto_shake.providers."<id>"] cache_ttl`.

#### Which timestamp "last request" means

`Session::prompt_cache_clock` (`core/src/session/prompt_cache_clock.rs`)
records a monotonic `Instant` immediately before each sampling request goes
out, in `try_run_sampling_request`. That instant is exactly when the
provider's cache entry for this thread was (re)written, which is the question
the TTL is asking. It is also the dedupe key: the cold-resume decision stores
the `Instant` it fired against, and the next sampling request supersedes it.

The last assistant message (what oh-my-pi's
`runCacheExpiredPrePromptShakeIfNeeded` keys on) was rejected: it differs from
the request timestamp only by one response's duration, which is noise against
TTLs measured in minutes to hours, and reconstructing it means walking history
on every pre-sampling check.

#### Surviving a process restart: seeding from resume

The clock above is per-process — an in-memory `Instant` cannot itself survive
a restart. But a session resuming a thread from disk is exactly the case the
cold-resume trigger most needs to cover (nothing else in the new process has
run a request yet, so the prompt cache is either warm from before the restart
or, more likely, long expired), so `Session::new` primes the clock once, at
construction, from a persisted "last activity" timestamp carried on
`ResumedHistory::last_activity_at` (`codex-rs/history/src/lib.rs`):

- Most resume paths (thread-store resume, multi-agent resume, thread fork)
  already load a `StoredThread` to get the history in the first place, and use
  `StoredThread::updated_at` — refreshed on every turn (see
  `codex-rs/thread-store/src/thread_metadata_sync.rs`), so it tracks "last
  request" closely enough for a TTL measured in minutes-to-hours, and free
  since no extra read is needed.
- `RolloutRecorder::get_rollout_history` resumes directly from a rollout file
  by path, with no `StoredThread` in hand. It instead carries forward the
  timestamp of the last `RolloutLine` it parses — that loop already walks
  every line, so remembering the last one is free too. This is the case the
  resume boundary drops per-line timestamps for, described above; carrying
  just the last one through `ResumedHistory` avoids reconstructing full
  `RolloutLine`-shaped history everywhere else.
- A fresh thread, and a fork built from an in-memory history snapshot with no
  backing store record (`fork_prepared_thread`), seed nothing — `None` — so
  the first turn is warm-by-definition, same as before this existed.

Seeding only ever primes the *first* idle window: `PromptCacheClock` still
stores a monotonic `Instant` internally, converting the wall-clock seed to one
at seed time (`Instant::now() - (Utc::now() - last_activity_at)`), so once the
first real `record_sampling_request` runs it overwrites the seed exactly like
any other request and dedupe behaves identically either way. See
`codex-rs/core/src/session/prompt_cache_clock.rs` for the exact conversion and
its edge cases (clock skew, timestamps older than the monotonic clock can
represent).

### Turn ordering

`/shake` refuses when `active_turn` is `Some`, and by the time `run_turn` runs,
`active_turn` *is* `Some` — so auto-shake cannot go through the manual entry
point. It is nevertheless safe at this exact point, and calls
`handlers::apply_shake` directly:

- `run_pre_sampling_compact` is the first thing `run_turn` does, before
  `capture_step_context`, so no step context has snapshotted this history yet —
  which is the guard's actual precondition.
- The turn's user input has not been recorded yet
  (`run_hooks_and_record_inputs(.., TurnStart)` comes later), so the rewritten
  history is exactly the settled history of previous turns.
- Auto-compaction already replaces history wholesale at this same point via
  `run_inline_compact` → `replace_compacted_history`.

No expected fingerprint is passed: the preview and the shake run back-to-back in
the same turn with no wait on client input, so there is no stale-confirmation
window.

### Subagents

Spawned subagent threads inherit `auto_shake` automatically:
`build_agent_shared_config` (`codex-rs/core/src/agent/child_config.rs`) clones
the parent `Config` wholesale and then refreshes only runtime-owned fields,
and subagent turns use the same automatic Shake policy before sampling. Note that the effective *model* may differ from the parent's, so a
subagent on a family with auto-shake off will not shake even when its parent
does — which is the intended per-model behavior.

On top of that inheritance, `[subagent_context_reduction]` (see
"Configuration" below) caps how high a child's limits can go. When enabled,
`build_agent_shared_config` takes the lower of the inherited value and the
configured `threshold_tokens` for both `model_auto_compact_token_limit` and
`auto_shake.max_threshold_tokens`, so a child's auto-compact limit and its
auto-shake threshold are both bounded by the cap, never raised by it. Nested
children (a subagent spawning its own subagent) apply the same `min()` again
against their own parent's already-capped config, so the cap only ever
tightens further down the tree. The root session's config is never touched by
`[subagent_context_reduction]`.

This child context policy is independent from parent scheduling. See the
[nested wake release notes](../../releases/2026-10-02-nested-wake-mode.md) for
which MultiAgentV2 child sessions wake on reports and why Exec roots continue
to poll.

Every fully prepared ordinary child request is checked before dispatch, including
initial input, tool continuations and rebuilt retries. The independent active
context cap applies to the complete estimated request even when auto-compaction
counts only the body after the prefix. Provider usage and local estimates remain
approximate. Reduction runs in the existing request loop and preserves completed
tools and running Code Mode work.

When provider usage is available, growth in instructions, tool schemas or output
schema is added to that accounting. Unknown prior request overhead is counted
conservatively when reusing a restored provider measurement.

When the prepared request reaches a limit:

- a **subagent** first tries auto-shake; if that brings it back under the
  limit, sampling continues without compacting. If auto-shake is skipped or
  insufficient, compaction runs next; if the thread is still at or over the
  limit after compaction, the turn ends with a context-window-exceeded error
  instead of sampling and compacting in a loop. The parent observes this as a
  failed child turn. An unchanged post-reduction context and policy do not
  trigger repeated insufficient compaction attempts.
- a **root** session skips straight to compaction and keeps sampling
  regardless of the post-compaction size, matching the pre-existing behavior.
- an explicit new-context-window request always compacts directly, for both
  roots and subagents, skipping the shake-first step entirely.

Ephemeral children never shake: auto-shake requires a persistent thread (step
3 of the decision sequence above) because `elide` needs artifact recovery, so
an ephemeral child falls straight through to compaction like any other
ephemeral thread.

Manual `/shake` remains an operator command for the current idle thread. Children
cannot request Shake themselves, and a parent cannot manually reduce a child's
history through a tool or RPC. Child reduction still runs automatically at the
existing safe request boundaries. Inline compaction now carries its trigger
through local, remote V2 and token-budget implementations, with user-request
reason and phase metadata on local and remote summarization requests. This does
not add a child maintenance entrypoint or change automatic eligibility.

Internally, Shake distinguishes applied content reductions, actual no-ops,
ephemeral skips, stale previews and failures (invalid seals, refused replacements
or an artifact save failure with no reduced content). A successful scan that only
advances the verified boundary is a no-op. A partially successful artifact pass
reports only committed reductions; its unprocessed suffix remains available for retry. Root
completion notices and manual protection windows retain their existing behavior.

A parent can inspect a child's context state without waiting for a failure:
`list_agents` reports a `context` field per agent
(`codex-rs/core/src/agent/types.rs` `AgentContextUsage`,
`codex-rs/core/src/tools/handlers/multi_agents_spec.rs` for the tool-output
description) with `active_tokens` (the current active-context token count),
`basis` (`usage` when it derives from the last model-reported usage plus a
local estimate of items recorded since, `estimate` when no usage has been
reported since the thread started or history was last rewritten), and
`last_reduction`, the most recent automatic reduction, or `null`, as `{at,
before_tokens, after_tokens (nullable), outcome}` where `outcome` is one of
`shaken`, `compacted`, `insufficient`, `failed`, or `cancelled`. Success means
the rebuilt prepared request passed the same admission check; failed or cancelled
compaction reports `after_tokens: null`.

### Observability

`/subagents` shows captured active context, child policy cap, usable model window,
selected model, accounting basis, snapshot age, provider-measurement age and the
last automatic reduction. Highlight a row to read the full metadata below the
list. Existing usage and turn-completion events update these rows; unavailable
metadata stays unknown, including when an old rollout is replayed.

`/status` shows `Shake watermark:` immediately below `Context window:`. The value
is the persisted exclusive history-item boundary: `42 items sealed` means those
42 history items are protected from further Shake. It is not a token count or
removable-context estimate. An invalid or unavailable seal shows `unavailable`;
`0 items sealed` requires a verified unsealed epoch.

A shake that changed anything emits:

- the persisted `CompactedItem` message, `[shake] context reduced surgically`
  for a manual shake, `[shake] context reduced surgically (automatic)` for the
  plain automatic pass, `[shake] context reduced surgically (automatic, cold
  resume)` for the prompt-cache-expiry pass, and `[shake] context reduced
  surgically (automatic, escalated)` for the escalated pass — the shared prefix
  keeps existing readers matching, the suffix lets benchmarks separate the four;
- a transcript `Warning` event, prefixed `⛭ shake:` (manual), `⛭ shake (auto):`
  (automatic), `⛭ shake (auto, cold resume):` (cold resume), or
  `⛭ shake (auto, escalated):` (escalated). The TUI strips the marker; it
  renders manual results as warnings and automatic results as info lines;
- a structured `INFO` log on target `codex_core::shake` with
  `trigger=manual|automatic|automatic_cold_resume|automatic_escalated`, `mode`,
  the per-category counts, and `tokens_freed`.

Auto-shake decisions themselves log on target `codex_core::auto_shake`: `INFO`
`"auto-shake triggered"` with the measured before/after tokens, shares, and an
`escalated` boolean, and `TRACE` `"auto-shake skipped"` with a `reason` of
`disabled`, `ephemeral_thread`, `no_context_window`, `below_threshold`,
`below_min_elidable_share`, or `below_min_savings` (also carrying `escalated`
when the skip belongs to the second pass).

A cold-resume shake additionally emits exactly one `INFO` line on the same
target — `"auto-shake cold resume: prompt cache expired"`, carrying `model`,
`provider`, `idle_secs`, `cache_ttl_secs` and `active_context_tokens` — at the
moment the trigger decides. When neither trigger fires, the `TRACE`
`"auto-shake skipped"` line carries both reasons: `reason` (the threshold
path) and `cold_resume_reason`, one of `disabled`, `cold_resume_disabled`,
`ephemeral_thread`, `cache_still_warm`, or `cold_resume_already_decided`.

#### `code-shake-stats` accounting semantics

`code-shake-stats` (`codex-rs/cli/src/bin/code_shake_stats.rs`) summarizes
recent Shake events and turn token usage from the local SQLite log store:

- **Observed token telemetry vs. subscription quota**: `cache reads` and
  `observed token usage` (`observed_total_tokens` in JSON) aggregate observed
  turn token telemetry across the reporting window. No independent
  provider-reported subscription-quota counter is currently available in local
  logs, so the human report explicitly marks the subscription quota counter as
  unavailable and `--json` emits a `subscription_quota` metadata object
  (`independent_counter_available: false`, `source: "unavailable"`,
  `legacy_quota_usage_tokens_semantics: "observed_total_tokens"`). Existing
  `quota_usage_tokens` JSON fields are preserved for compatibility and equal
  `observed_total_tokens`.
- **Observed usage vs. Shake estimates**: per-model and top-level
  `observed_total_tokens` / `cache_read_tokens` cover all observed turn usage
  rows in the window (including turns outside Shake follow-up windows), whereas
  `cache_rewrite_burn_tokens`, `incremental_cache_rewrite_tokens`,
  `likely_saved_tokens`, and `net_estimated_tokens` are inferred Shake proxies
  and estimates rather than confirmed plan quota savings.
- **Non-overlapping and model-aware attribution**: follow-up turns on a thread
  are attributed to at most one Shake (bounded by the next Shake on the same
  thread and by `--following-turns`) and stop if a following turn explicitly
  switches to a different model. Missing or empty model fields stay `"unknown"`
  without cross-leaking across threadless log rows.
- **Cache-staleness classification**: each Shake uses the shared cache-staleness
  classifier (`warm`, `likely_expired`, or `unknown`) reconstructed from the
  preceding `codex_core::sampling_request_started` timestamp. `likely_expired`
  Shakes charge `0` incremental cache rewrite tokens; `unknown` Shakes are
  flagged as `provisional`.

## Configuration

All keys live under `[auto_shake]` in `~/.codex/config.toml`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `auto_shake.threshold` | `"off"` \| percent \| tokens \| `"inherit"` | `60%` | Global threshold: shake once active context reaches this percent of the resolved context window (or this many absolute tokens), or `"off"` to disable globally. `"inherit"` is invalid here — there is nothing for the global scope to inherit from. |
| `auto_shake.min_elidable_percent` | int 0–100 | `30` | Skip when the preview would free less than this percent of the measured context |
| `auto_shake.min_savings_tokens` | int ≥ 0 | `4000` | Skip when the preview would free fewer than this many tokens, even if `min_elidable_percent` is cleared. Global only (no per-family override), matching oh-my-pi's `minSavings`. |
| `auto_shake.models.<family>.threshold` | `"off"` \| percent \| tokens \| `"inherit"` | per-family (below) | Per-family threshold. `"inherit"` defers to the resolved global `auto_shake.threshold`; an explicit `"off"`, percent, or absolute token count wins over the global value. |
| `auto_shake.models.<family>.min_elidable_percent` | int 0–100 | `30` | Per-family minimum elidable share |
| `auto_shake.cold_resume` | bool | `true` | Enable the cold-resume (prompt-cache-expiry) trigger. `false` disables just this trigger, leaving the threshold triggers alone. Global only — prompt-cache lifetime is a property of the provider, not the model family. |
| `auto_shake.cache_ttl` | duration | per-provider (below) | Prompt-cache TTL override applied to **every** provider at once. |
| `auto_shake.providers.<id>.cache_ttl` | duration | per-provider (below) | Prompt-cache TTL for one `model_providers` id. Highest precedence. |

A duration is either a bare integer number of seconds (`300`) or a string with
a single `s`/`m`/`h`/`d` suffix (`"90s"`, `"30m"`, `"1h"`, `"2d"`). `0` is
legal and means "always expired"; negative values are a config error.

`threshold = "off"` disables **all** auto-shake for that scope, cold resume
included — otherwise there would be no way to opt a model out of shaking
entirely. `cold_resume = false` is the narrower switch that disables only the
prompt-cache-expiry trigger.

A percent value accepts either an integer 1–100 (`40`) or a percent string
(`"40%"`). An absolute token count accepts a string with a `k` suffix
(`"160k"`) or a bare integer/string above 100 (`160000`, `"200000"`).

**Disambiguating a bare integer** (no `%` or `k` suffix): `1..=100` is a
percent, anything above `100` is an absolute token count. `0` and negative
values are rejected for every numeric form with a config error.

### `[subagent_context_reduction]`

This table caps subagent limits rather than configuring auto-shake itself;
see "Subagents" above for how the cap is applied.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `subagent_context_reduction.enabled` | bool | `true` | Apply the cap to spawned and resumed children. |
| `subagent_context_reduction.threshold_tokens` | int > 0 | `272000` | Independent cap on the complete prepared child request; also bounds inherited auto-compaction and auto-shake limits. `0` is rejected with a config error. |

This cap controls child context reduction, not whether a parent polls for child
results. The separate root polling setting and its default are documented in
[wake mode](../../README.md#wake-mode-for-multi-agent-orchestrators).

Under `model_auto_compact_token_limit_scope = "body_after_prefix"`, the
inherited auto-compaction limit applies to body tokens. The independent child
active-context cap still applies to the complete prepared request.

### Precedence

Highest wins:

1. a family's explicit `"off"`, percent, or absolute token count (user-set,
   or the built-in family default),
2. a family's `"inherit"` (user-set, or the built-in family default),
   resolving to the global value,
3. the global `auto_shake.threshold` (user-set, or the built-in `60%`
   default).

In other words: a family wins whenever it commits to a value, and only defers
via `"inherit"`. This is the opposite of the old scheme, where a global key
always overruled every per-model entry — that meant there was no way to opt a
single family out (or in) without also touching every other family's
behavior. Now `[auto_shake.models."gpt-6-astra"] threshold = "off"` disables
just Astra while `gpt-5.6` keeps its own absolute default, and raising the
global default only raises the families that still say `"inherit"` (that is,
any family with no built-in default of its own, unless the user overrides it).

### Built-in family defaults

| Family | `threshold` | `min_elidable_percent` |
| --- | --- | --- |
| `gpt-5.6` (sol / terra / luna) | `160000` (absolute tokens) | `30` |
| `gpt-6-astra` | `40%` | `30` |
| anything else | `inherit` (→ `60%` by default) | `30` |

Astra is on at a percent because the benchmark shows a shake costs one
uncached request and pays back within ~6 requests at typical 300k contexts.
gpt-5.6 is on at an absolute token count instead of a percent — see "Why
gpt-5.6 defaults to an absolute token count" above. Since the built-in default
is now an explicit value rather than `"inherit"`, a global `auto_shake.threshold
= "off"` no longer disables gpt-5.6; set `[auto_shake.models."gpt-5.6"]
threshold = "off"` (or `"inherit"`, to defer to the global value again).

Unlisted families inherit the global default rather than defaulting to off:
auto-shake is on by default for every model, deferring to whatever the global
threshold resolves to.

### Family matching

A family key matches a model slug that equals it, or extends it with a `-`
suffix — `gpt-5.6` matches `gpt-5.6-sol`, `gpt-5.6-terra` and `gpt-5.6-luna`,
but not `gpt-5.61-sol`. Provider and region qualifiers are stripped first, so
`us.openai.gpt-5.6-sol`, `global.openai.gpt-5.6-luna` and
`bedrock/openai.gpt-5.6-sol` all match `gpt-5.6`.

### Examples

Accept the defaults (unlisted families inherit 60%, astra at 40%, gpt-5.6 at
an absolute 160k tokens) — no config needed.

Shake earlier and require a bigger win, for every family still on `inherit`:

```toml
[auto_shake]
threshold = "50%"
min_elidable_percent = 40
```

Give astra a different threshold than the global default:

```toml
[auto_shake.models."gpt-6-astra"]
threshold = 70
```

Run a very large context window and want gpt-5.6 to shake even earlier than
the 160k default:

```toml
[auto_shake.models."gpt-5.6"]
threshold = "120k"
```

Turn auto-shake off for one family, leaving everything else inheriting the
global value:

```toml
[auto_shake.models."gpt-6-astra"]
threshold = "off"
```

Trust a provider's prompt cache for longer than the built-in five-minute
fallback, and shorten the global default for everything else:

```toml
[auto_shake]
cache_ttl = "10m"

[auto_shake.providers."amazon-bedrock"]
cache_ttl = "1h"
```

Keep the threshold triggers but never shake just because the thread went idle:

```toml
[auto_shake]
cold_resume = false
```

Disable auto-shake entirely. `gpt-5.6` and `gpt-6-astra` have built-in family
thresholds that win over the global value, so point them back at it:

```toml
[auto_shake]
threshold = "off"

[auto_shake.models."gpt-5.6"]
threshold = "inherit"

[auto_shake.models."gpt-6-astra"]
threshold = "inherit"
```

Lower the subagent cap so children shake and compact earlier than the
272,000-token default, or turn the cap off entirely:

```toml
[subagent_context_reduction]
threshold_tokens = 120000
```

```toml
[subagent_context_reduction]
enabled = false
```

## Thread context selections

Every agent can inspect and tune its own automatic context settings — and a
parent agent can inspect and tune any loaded direct or transitive open
descendant — through the built-in tools (`get_context_settings` and
`update_context_settings`), available even when multi-agent collaboration is
disabled. Operator clients share the same backend through app-server v2
(`thread/contextSettings/read`, `thread/settings/update`'s `contextSettings`
field, and `ThreadSettings.contextSettings` on `thread/settings/updated`),
including owner-configured loaded multi-agent v2 sub-agents. In the TUI,
`/context` — also reachable from `/config` → `Sessions` → `Context settings` —
uses those same v2 RPCs with no separate UI policy store. Neither inspection
nor tuning launches a model, starts a delegated task/turn, or runs Shake or
compaction. An accepted write updates only the targeted thread's defaults and
next uncaptured request boundary without clearing `last_started_turn_id`,
superseding an active assignment or automatic continuation, or rewriting global
config, ancestors, siblings, or untouched descendants. Already-captured
in-flight requests retain their settings, and ongoing tool, MCP, Code Mode,
and environment bindings remain intact.

| Thread field | Values and baseline |
| --- | --- |
| `shake_threshold` | `Off`, `Percent { percent: 1..=100 }`, or positive `Tokens`; omission uses the family-resolved startup baseline above. The thread choice wins after family resolution. |
| `shake_cold_resume` | Boolean; baseline enabled. `Off` suppresses this trigger too. |
| `shake_min_elidable_percent` | 0–100; baseline 30%, with configured family/global safeguards retained. |
| `shake_min_savings_tokens` | Nonnegative tokens; baseline 4,000. |
| `compaction_threshold` | Positive `Tokens` or explicit `ModelDefault`; omission follows configured/inherited tokens or the catalog default. There is no automatic compaction Off. |
| `compaction_scope` | Existing `Total` or `BodyAfterPrefix`; baseline Total. |
| `post_turn_compaction_percent` | 0–100 percent of usable full model window; baseline zero. Zero disables the post-turn trigger, as in startup configuration. |
| `child_reduction_enabled`, `child_reduction_threshold_tokens` | Boolean and positive tokens; configured baseline enabled at 272,000, bounded by a smaller usable model window. |

### Model tools, parent targeting, and v2 contract

Caller identity is always derived strictly from the trusted
`ToolInvocation.session` — never from model arguments. Model-facing outputs
and errors are bounded to at most 4,096 UTF-8 bytes and 768 approximate
tokens, with no history content, family/provider maps, implicit wakes, or
polling.

- `get_context_settings`: takes `{}` for self, or `{"target": "<path-or-id>"}`
  for self or an owned direct/transitive open descendant (unknown fields,
  explicit `null`, and empty/whitespace targets are rejected). Returns
  `applies_at: "next_uncaptured_request"`, optional `target` (canonical path
  or thread ID when targeted), `snapshot` (`published_revision`,
  `captured_revision`, `pending_next_request`), `policy` (`requested`,
  `baseline`, `effective`, `model`, `model_provider_id`, window bases,
  effective thresholds, and inherited child default/cap), and `usage` (read
  strictly from `context_usage_snapshot`, or `null` when no observation has
  been captured).
- `update_context_settings`: accepts an optional `target` plus either
  `{"reset": true}` alone to clear the targeted thread's overrides and restore
  its configured or inherited baseline, or any non-empty subset of the nine
  fields above. Unknown fields, explicit `null` field values, combining
  `reset: true` with override fields, empty patches, and out-of-range numeric
  values are rejected atomically with no partial writes.

#### Trusted ancestry and denial behavior

Name or ID resolution alone never authorizes inspection or mutation. When
`target` is supplied, the controller resolves the path or thread ID relative
to the caller and verifies ownership through the shared same-runtime ancestry
helper (`codex-rs/core/src/agent/control/ancestry.rs`):

- Both caller and target must belong to the same `AgentRegistry` allocation
  (`Arc::ptr_eq`) and session tree, and the target must be either the caller
  itself or a direct/transitive open descendant in the spawn graph and
  registry (using whole-segment `AgentPath::is_ancestor_of`).
- Siblings, prefix-collision siblings (for example `/root/worker_2` targeted
  by `/root/worker`), ancestors (parent or root), cousins, internal/review
  sub-agents, foreign/cross-runtime threads, and forged/unknown targets are
  rejected with a bounded error and zero side effects.
- Explicitly closed descendants fail as closed.
- Unloaded open descendants (evicted or cold on disk) fail explicitly as
  unavailable; neither read nor write implicitly reloads an unloaded agent
  from caller configuration or launches a model/turn.

Bounded self-tool update example:

```json
{
  "shake_threshold": { "type": "percent", "percent": 50 },
  "post_turn_compaction_percent": 75
}
```

Bounded parent-to-descendant inspect, tune, and reset examples:

```json
{
  "target": "/root/worker"
}
```

```json
{
  "target": "/root/worker",
  "shake_threshold": { "type": "tokens", "tokens": 200000 },
  "child_reduction_threshold_tokens": 250000
}
```

```json
{
  "target": "/root/worker",
  "reset": true
}
```

Bounded targeted readback shape (for an active transitive descendant):

```json
{
  "applies_at": "next_uncaptured_request",
  "target": "/root/worker/sub",
  "snapshot": {
    "published_revision": 2,
    "captured_revision": 1,
    "pending_next_request": true
  },
  "policy": {
    "model": "gpt-5.6-sol",
    "model_provider_id": "openai",
    "resolved_context_window": 272000,
    "usable_context_window": 258400,
    "shake_threshold_tokens": 136000,
    "compaction_scope_token_limit": 244800,
    "inherited_child_default_tokens": 120000,
    "inherited_child_active_cap": 120000
  },
  "usage": null
}
```

When a write runs inside an active request (on self or on a running
descendant), `published_revision` advances while `captured_revision` remains
on the revision captured by the in-flight request, so `pending_next_request`
is `true` until the next uncaptured request boundary captures the new
`ResolvedStepSettings` snapshot (including refreshed compaction-dependent
model metadata). Automatic Shake, scoped compaction limits, prepared child
admission, post-turn compaction decisions, context observations, and new-child
spawn overlays all read that coherent captured selection. Active assignment,
queued work, continuation, and parent/root attribution remain intact, and the
existing `ThreadSettingsApplied` / `thread/settings/updated` event transport
publishes the applied/pending snapshot without agent polling.

Operator v2 clients use the same serialized settings backend while preserving
the existing app-server transport/auth trust boundary (no fictitious
connection-to-agent-root identity is invented, and authority is never inferred
from subscriptions):

- `thread/contextSettings/read` (`{"threadId": "..."}`) returns
  `{appliesAt, snapshot, usage}` for any loaded open thread, including an
  owner-configured loaded multi-agent v2 sub-agent, without preparing a
  request, mutating observation timestamps, or launching a model.
- `thread/settings/update` accepts optional `contextSettings`:
  `{"type": "patch", "overrides": { ...camelCase fields... }}` or
  `{"type": "reset"}`. Accepted updates publish to `ThreadSettings.contextSettings`
  on `thread/settings/updated` without starting a turn.
- For multi-agent v2 sub-agents, only narrow context-settings-only
  `thread/settings/update` requests (`contextSettings` alone, with every other
  override field omitted), `thread/contextSettings/read`, and explicit
  safe-boundary context maintenance (`thread/shake/preview`,
  `thread/shake/start`, and `thread/compact/start`) are admitted.
  Ordinary direct user input (`turn/start`, `turn/steer`, queue/goal routes),
  revert (`thread/revert`), shell execution, and non-context-settings
  `thread/settings/update` mutations (such as `model`, `cwd`, `sandboxPolicy`,
  `approvalPolicy`, `permissions`, `environments`, or mixed updates) remain
  rejected with `direct app-server input is not allowed for multi-agent v2 sub-agents`.
- Unloaded multi-agent v2 sub-agents are never silently restored from caller
  configuration on these routes; context-settings and maintenance RPCs fail
  explicitly and instruct the caller to resume the sub-agent through its owning
  parent first. Closed sub-agents fail as closed.

### Explicit child Shake and Compact

Parents and operators can request surgical Shake or context compaction for an
open, loaded MultiAgentV2 child — including while the child is active — without
interrupting or replacing its ongoing assignment:

- **Parent-agent tools** (`shake_agent`, `compact_agent`):
  - `shake_agent` accepts `{"target": "<path-or-id>", "mode": "elide"|"images"|"thinking", "preview": false|true, "expected_fingerprint": "<sha1>"}` (`mode` defaults to `"elide"`).
  - `compact_agent` accepts `{"target": "<path-or-id>"}`.
  - Caller identity is derived strictly from the trusted `ToolInvocation.session`,
    and `target` is verified via `codex-rs/core/src/agent/control/ancestry.rs`
    (same-runtime direct/transitive open descendant only; self, siblings,
    ancestors, unrelated trees, closed agents, and unloaded agents are rejected
    without reloading).
  - When `preview: true`, `shake_agent` measures a copy of the child's current
    history with no artifact writes or model requests and returns a fingerprint
    that can be passed as `expected_fingerprint` on confirmation.
  - Non-preview calls return synchronously with `{request_id, target, operation, mode?, accepted: true, state: "queued_for_active_turn"|"admitted_idle", note}` without waiting on the child.
  - Later completion is delivered back to the parent as a bounded correlated
    `context_maintenance_result` JSON payload over the existing attributed
    queue-only inter-agent path (`trigger_turn: false`, `AgentCommunicationKind::Message`),
    separate from terminal assignment/report publication and without creating an
    implicit new task or polling loop. If the parent is closed or delivery is
    unavailable, mailbox/session lifecycle drops delivery cleanly with no durable
    operation ledger.
- **Operator v2 RPCs and `/subagents` picker**:
  - `thread/shake/preview`, `thread/shake/start`, and `thread/compact/start`
    route MultiAgentV2 sub-agents through the same safe-boundary backend while
    keeping direct user input, revert, shell, and non-context settings blocked.
  - In the TUI `/subagents` picker, `m` triggers `compact` and `h` previews and
    confirms `shake` (using `/shake`'s default `elide` mode and preview
    fingerprint) for the selected open subagent, rebindable under
    `[tui.keymap.subagents]`. API success reports queued/started state rather
    than claiming immediate completion.
- **Safe-boundary timing, preservation, and truthful outcomes**:
  - Active children consume queued maintenance inside `run_sampling_request`
    (`ChildRequestAdmission`) before the next provider request — rebuilding the
    prompt and sealed `ShakeRequestGuard` in place while retaining the running
    Code Mode worker, `executed_tool_calls`, MCP bindings, `TurnContext`,
    assignment identity, parent/root attribution, queued input, tool outputs,
    and selected settings — or at the final-response / turn-end safe boundary if
    no follow-up sample occurs.
  - Manual Shake invokes `apply_shake` with the requested mode and
    `MANUAL_PROTECT_TOKENS` even below automatic thresholds; explicit Compact
    invokes `run_inline_compact` (local, remote v2, or token-budget) with
    `CompactionTrigger::Manual` and `CompactionReason::UserRequested`.
  - If a request arrives while a turn is finishing, turn completion hands off
    atomically into an isolated idle maintenance task before any new assignment
    can start; maintenance never silently targets a different future assignment.
  - Idle maintenance reserves `active_turn` atomically without `spawn_task`,
    leaves queued mailbox messages untouched, skips subagent slot blocking, and
    never publishes a terminal child assignment report on any outcome.
  - Capacity is bounded to one pending or in-flight explicit maintenance request
    per target (duplicate/concurrent requests are rejected). Results report
    exact status (`applied`, `noop`, `skipped`, `stale`, `cancelled`, `failed`)
    and leave `tokens_after: null` whenever reduction did not produce a
    trustworthy post-size; existing automatic context-limit admission remains
    the safeguard.

### Interactive `/context` inspector and `/config` entry

Run `/context` directly (available while idle, during an active turn, in side
conversations, and while viewing a spawned child thread) or open `/config` →
`Sessions` → `Context settings` to inspect and edit the currently displayed
thread through `thread/contextSettings/read` and narrow
`thread/settings/update` (`contextSettings` only):

- **Policy, window basis, and timing:** displays the selected model/provider,
  resolved raw window versus usable model window, effective auto-Shake
  threshold (raw window), compaction threshold and scope (`Total` versus
  `Body after prefix`, explicitly distinct from full usable-window admission),
  each field's effective value with `(default)`/`(override)` and baseline when
  overridden, and the backend's `appliesAt` (`next_uncaptured_request`) plus
  `published_revision` / `captured_revision` / `pending_next_request` state so
  in-flight requests keeping prior settings are clearly distinguished from
  edits pending the next uncaptured request.
- **Inherited child defaults vs. child active cap:** on a root thread,
  `/context` labels child-reduction settings as defaults for spawned
  descendants (`does not cap root`). When you switch to a loaded open child
  thread via `/subagents` (or `Alt+Left`/`Alt+Right`) and run `/context` (or
  `/config` → `Sessions` → `Context settings`), the view shows that child's
  label, inherited child default, and full-request `inherited_child_active_cap`
  (distinct from compaction body scope). Unloaded or closed children display
  the backend's explicit error without triggering a reload, model turn, or
  maintenance.
- **Captured usage freshness:** displays the existing `usage` snapshot with
  its active token count, accounting basis (`usage + estimate` or
  `estimate only`), original captured model (labelled `(prior model)` when it
  differs from the current policy model), observation age, provider-usage age,
  optional Shake seal watermark, and last reduction record. Missing or
  unavailable timestamps/windows/models remain explicitly labelled `unknown`
  or `none`; inspecting never prepares a request or refreshes clocks.
- **Editing and reset (tuning ≠ maintenance):** supports editing all nine
  thread context settings above (with presets plus custom numeric/threshold
  entry using the same `%`/`k`/`m`/`off`/`default` rules) and **Reset to
  defaults** (`{"type": "reset"}`) to restore configured or inherited
  baselines. Tuning only adjusts automatic future-request thresholds — it
  never runs manual `/shake`, triggers `/compact`, starts a turn, or rewrites
  `config.toml`. Manual maintenance remains `/shake` and `/compact`.

### Capture freshness, safeguards, and persistence

`get_context_settings`, `thread/contextSettings/read`, and
`CodexThread::context_settings_snapshot()` read existing captured policy and
`context_usage_snapshot` without preparing a request or changing history,
artifact files, observation timestamps, or the Shake seal watermark. Policy
readback reflects the latest published selection, whereas `usage` describes the
most recent captured request (possibly an earlier model/request) and remains
`null`/unavailable when no observation exists, including on legacy rollouts.

Shake percentages use the resolved raw model window. Shake token triggers are
bounded by a known raw window and any internal child cap. Total compaction
retains the model's 90% upper bound; BodyAfterPrefix retains its configured body
limit. Full prepared-request admission remains independent and enforces the
usable model window even when optional early triggers (such as auto-Shake or
`child_reduction_enabled`) are disabled. Provider/family maps and cache TTL
remain startup configuration, not thread controls; the internal Shake maximum
is not exposed as a setter.

Omitted fields preserve the current selection. Reset removes this thread's
choices and recovers the configured/inherited baseline. Explicit ModelDefault
instead bypasses a configured compaction token limit and resolves the captured
model's catalog default. Invalid multi-field patches commit no fields.
`CodexThread::context_settings()` returns requested choices, a scalar baseline,
effective values, the selected model/provider and both window bases. It does
not prepare a request or refresh usage observations. A root's child threshold
is a descendant default; only children report an inherited active cap.

New children inherit the invoking step's sparse choices and unprojected
startup baseline, then resolve them against their final selected model. The
original compaction and internal Shake limits survive the inherited minimum
clamp, nesting and saved state. Raising a child threshold or disabling its
reduction clamp can therefore recover those limits. Reset restores its
inherited choices. Mandatory usable model-window admission and ephemeral-thread
recovery restrictions still apply.

For example, with a raw 400,000-token window, a thread Shake override of 50%
selects 200,000 tokens. A child threshold of 120,000 caps that child at 120,000;
a later raise to 250,000 allows the Shake threshold to return to 200,000. The
root retains the 200,000-token trigger. Compaction body-scope readback does not
represent the child's full active-context admission limit.

Selections and the retained child baseline use existing owned
`ThreadSettingsApplied` checkpoints and explicit runtime restore. Resume uses
the latest snapshot belonging to the resumed thread; old snapshots without the
field load defaults. Full and partial forks use the supplied history boundary,
then checkpoint the new thread's own settings. A root fork retains saved
descendant defaults and un-clamped inputs without acquiring a child active cap.
A later source update or copied parent event cannot overwrite its owned selection. In-memory
acceptance precedes event persistence. For persistent threads, disk durability
is only established by the existing successful checkpoint/flush barrier. A persistence failure does
not roll back settings already consumed by a request.

## Maintenance

`[auto_shake]` lives in `ConfigToml` (`codex-rs/config/src/config_toml.rs`), so
changing it requires regenerating the committed config schema:

```
just write-config-schema
```

`core::config::schema_tests::config_schema_matches_fixture` fails otherwise.

## Benchmark

A retention benchmark for shake — methodology, harness code, and measured
results — is in [docs/shake-bench/README.md](shake-bench/README.md).
