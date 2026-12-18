# Configuration

For basic configuration instructions, see [this documentation](https://developers.openai.com/codex/config-basic).

For advanced configuration instructions, see [this documentation](https://developers.openai.com/codex/config-advanced).

For a full configuration reference, see [this documentation](https://developers.openai.com/codex/config-reference).

## Composer word completion

Word completion is on by default in the interactive terminal composer. It runs
locally, using a built-in English vocabulary and words in your draft. For
example, typing `We should sched` can show `ule` in dim text at the cursor.
The suggestion becomes part of your draft when you accept it. The composer
hides suggestions in recognized code and file paths and while a completion
menu is open.

With the default shortcuts, Right Arrow accepts a visible suggestion without
adding a space, and Tab accepts a visible suggestion and adds a space at the end
of the draft—both while Codex is idle and while a task is running. When word
completion is enabled, plain Tab does not submit an idle draft (use Enter to
send). While a task is running and no suggestion is visible, Tab keeps its usual
role of queuing the draft.

Type an uncommon word yourself and finish it with a space, a newline, or by
submitting the draft. For example, after typing `Lasse` and a space, try `Ask Las`
to see the learned spelling. The completion history records individual words
you finish typing yourself. Pasted words and accepted suggestions are excluded.
By default, it saves up to 512 recent words with their original casing in
`word_completion_history.json` in your Codex home. Later terminal sessions using
that same Codex home can reuse them. With `history.persistence = "none"` or in
an ephemeral session, the personal vocabulary stays in memory for that launch.

To turn word completion off, add this to `config.toml`. This also restores
plain Tab sending an idle draft:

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
