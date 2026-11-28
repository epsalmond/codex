# Configuration

For basic configuration instructions, see [this documentation](https://developers.openai.com/codex/config-basic).

For advanced configuration instructions, see [this documentation](https://developers.openai.com/codex/config-advanced).

For a full configuration reference, see [this documentation](https://developers.openai.com/codex/config-reference).

## Composer word completion

The interactive terminal composer suggests the rest of a word while you type.
It starts with a built-in English vocabulary and uses nearby words in the draft
to rank matches. Finishing an uncommon word by hand lets the composer suggest
its spelling the next time you type its prefix. It keeps up to 512 such words in
your Codex home in `word_completion_history.json`, with their original casing.
With `history.persistence = "none"` or in an ephemeral session, newly learned
words stay in memory. Word completion is enabled by default and runs locally
without model requests.

Use Right to accept a visible suggestion. When Codex is idle, Tab can also
accept it. During a task, Tab queues the text you typed.

To turn word completion off, add this to `config.toml`:

```toml
[tui]
word_completion = false
```

## Lifecycle hooks

Admins can set top-level `allow_managed_hooks_only = true` in
`requirements.toml` to ignore user, project, and session hook configs while
still allowing managed hooks from requirements and managed config layers. This
setting is only supported in `requirements.toml`; putting it in `config.toml`
does not enable managed-hooks-only mode.
