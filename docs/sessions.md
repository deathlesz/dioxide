# Sessions

[Usage](../README.md) · [Commands](commands.md) · [Keybindings](keybindings.md) · [Configuration](configuration.md)

A session is an append-only JSONL journal plus attachments under `$XDG_STATE_HOME/dx/sessions/<id>/`. Journals can contain prompts, replies, display-only reasoning, tool calls/results, file contents, attachment paths, and provider continuation state. Treat them and their exports as sensitive.

One writer owns a journal at a time. A torn final record can be repaired on load; a broken header or earlier corruption prevents loading. Journals do not rotate automatically, and a session only accepts its own writer's lock.

## Checkpoints

Compaction changes the next model request, not the journal. Resume and fork rebuild the latest committed checkpoint, selected historical user text and retained messages from original positions. Older journals without checkpoint metadata keep the original summary-and-tail behavior. Rewind drops checkpoints that read past the retained history. Speculative work is never restored.

Expand **Compacted** for the cutoff, message counts and summary. A prefix checkpoint describes the state *at the cutoff*, not the final result. A full checkpoint can overlap the retained suffix: those events happened once. Larger successful tool results from older exchanges may appear as labeled excerpts to the model; the original output remains in scrollback.

## Resume and continue

```bash
dx --resume <id>          # resume a saved session by id
dx --continue             # resume the newest saved session for this project
dx --continue run "..."   # continue from the CLI headless frontend
```

- `--continue` resolves the newest saved session for the current project root and fails with `dx: no saved sessions to continue for <project-root>` (exit 1) when there is none. It conflicts with `--resume`.
- Headless resume/continue uses the session's saved model when no configured model overrides it; `dx run` never reads the TUI's `last_model.json`. It still checks credentials for the selected route and fails before starting the turn with exit code 2, leaving the journal unchanged.
- In the TUI, `/resume [session-id]` opens or resumes a saved session; a bare `/resume` opens the session picker. The picker's title shows its delete controls: press `Delete` (or `Ctrl+D`) once to arm, then `Delete`/`Ctrl+D` again to delete the highlighted session, or `Esc` to cancel. Deleting an active session is refused with a warning.
- On normal TUI exit or signal termination, a resumable session prints `To resume this session: dx --resume <id>`. Headless stdout/stderr stays script-clean and never prints that hint.
- `/new` starts a fresh session; `/fork` copies the active conversation into an independent session; `/handoff` summarizes the session and continues in a new one.

## List, inspect, export, delete, and prune

```bash
dx sessions [--json]
dx sessions show <id> [--json]
dx sessions export <id> [--format markdown|json] [--json]
dx sessions delete <id> [--yes]
dx sessions prune [--older-than DAYS] [--yes]
```

- `dx sessions` lists saved sessions with metadata and titles. `--json` prints an array. Unsafe storage (symlinked session directories or journals, non-regular journals) is skipped with warnings.
- `dx sessions show <id>` renders the session as Markdown with terminal control characters escaped; `--json` renders the same structured document as `export --format json`. Both print the sensitive-content warning to stderr.
- `dx sessions export <id>` defaults to Markdown. `--format markdown|json` explicitly selects the format and wins over `--json` regardless of argument order. JSON exports have `schema_version: 1` and include session metadata and messages with reasoning blocks.
- Both `show` and `export` print this warning to stderr:

  > session exports contain the full transcript: prompts, assistant replies, displayed reasoning, tool arguments, tool output, file contents, attachment paths, and provider continuation state; they can include secrets and other sensitive data. Store and share them carefully.

- `dx sessions delete <id>` prompts `Delete session <id>? [y/N]` on a terminal. Without a terminal, it refuses with `dx: refusing to continue without confirmation; pass --yes when stdin is not a terminal`; pass `--yes` to delete noninteractively. It refuses an active session (lock held) and any unsafe session storage path without removing it.
- `dx sessions prune [--older-than DAYS]` deletes listing-visible, prompt-bearing sessions whose newest message is older than the cutoff (default 30 days). It confirms the same way (`Delete saved sessions older than N days? [y/N]`, or requires `--yes` noninteractively), skips active sessions with `dx: warning: skipping active session <id>`, and warns and leaves damaged or unsafe session storage untouched. Promptless/attachment-only session directories are left for explicit delete or a future retention policy.
- Destructive deletes do not rewrite the usage ledger. `dx usage --rebuild` reconciles the ledger with surviving journals rather than erasing it: journal records are reprojected, while ledger entries without a surviving journal (including deleted sessions) are retained.

Session identifiers are validated before filesystem access. Path traversal such as `../victim`, a symlinked session directory, a symlinked journal, or a directory where a journal should be are all rejected (`invalid session id` or `unsafe session storage path`); deletions only remove a checked session directory after taking its writer lock.

## Rewind

In the TUI, press `Esc` twice while idle with no draft or overlay consuming it to open rewind selection:

- `↑`/`k` and `↓`/`j` move among ordinary user prompts; the newest is highlighted first.
- `Enter` selects the highlighted prompt. That prompt and every message after it leave the active conversation, and the selected prompt's text is put back in the composer for editing. Any dropped images are removed from the session's retained attachments.
- `Esc` cancels rewind without changing the conversation. `Ctrl+C` keeps its usual cancel/quit meaning and closes rewind.

Rewind records a durable `rewind` transition in the append-only journal, so a later resume loads the truncated conversation while keeping the journal and historical usage totals. It does not undo file edits, shell side effects, or provider charges. Rewind is refused while a turn is running, discovery is pending, follow-ups are queued, or journal writes are blocked; a refused rewind changes nothing.

Rewind is available only in the TUI; `dx run` has no rewind command. See [Keybindings](keybindings.md#rewind-selection) and [Behavior](design.md#d11--sessions-context-and-usage).
