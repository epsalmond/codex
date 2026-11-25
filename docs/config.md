# Configuration

For basic configuration instructions, see [this documentation](https://developers.openai.com/codex/config-basic).

For advanced configuration instructions, see [this documentation](https://developers.openai.com/codex/config-advanced).

For a full configuration reference, see [this documentation](https://developers.openai.com/codex/config-reference).

## Composer word completion

The interactive terminal composer suggests the rest of a word while you type.
It starts with a built-in English vocabulary and uses nearby words in the draft
to rank matches. As you submit prompts, it also learns recent words in memory.
Word completion is enabled by default and runs locally without model requests.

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
