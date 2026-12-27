# Keybindings

[Usage](../README.md) · [Commands](commands.md) · [Sessions](sessions.md) · [Troubleshooting](troubleshooting.md)

The composer and dashboard keys below apply when no modal surface is in front of them. Dialogs, pickers, drawers, questions, and the trust prompt take keys first; `Esc` closes or backs out one layer at a time.

## Composer and interruption

| Key | Action |
| --- | --- |
| `Enter` | Submit the composer (or activate the highlighted completion). While a turn is busy, steers it after the current step (no images). |
| `Ctrl+Q` | Queue the composer as a follow-up while a turn is running (waits for the command catalog/skills to settle for slash skills). |
| `Alt+Up` | Dequeue the most recently queued follow-up back into the composer. |
| `Esc` | Interrupt the coordinator's running turn; members keep working. Closes the current overlay/drawer or clears the draft/selections when idle. |
| `Ctrl+C` | While busy, cancel the coordinator and stop members; when idle, quit. |
| `Ctrl+D` | Quit when the composer is empty; otherwise delete forward. `/quit` also leaves. |
| `Ctrl+V` | Paste a clipboard image into the draft (`wl-paste`/`xclip` etc. depending on the session). |
| `Tab` | Toggle coding/plan mode when no completion popup is active; when completions are visible, complete the selected completion. |
| `?` | Open the command palette/help when the composer is empty; otherwise inserts `?`. |
| `/` | Open slash-command completions |
| `PageUp` / `PageDown` | Page the active transcript scrollback |
| `↑` / `↓` | Recall prompt history in a one-line composer; `↓` also opens the activity drawer when nothing is recalled/visible |
| `F2` | Enter/exit transcript focus mode (`↑↓` move, `Enter` toggle, `Esc` back) |

Editor motion and line-editing chords follow Emacs-style bindings: `Ctrl+A`/`Ctrl+E` line start/end, `Ctrl+B`/`Ctrl+F` character motion, `Ctrl+P`/`Ctrl+N` or `Alt+B`/`Alt+F` line/word motion, `Ctrl+K`/`Ctrl+U`/`Ctrl+W` kill, `Ctrl+Y` yank, `Ctrl+H`/`Backspace`, `Ctrl+D`/`Delete`, and `Ctrl+M` inserts a newline. Terminals also send bracketed paste as one edit.

## Mode, reasoning, and transcript

| Key | Action |
| --- | --- |
| `Ctrl+O` | Expand/collapse tool output and agent/skill card details in the active transcript view (root or member); in ChatGPT sign-in, opens the authorization URL |
| `Ctrl+R` | Show/hide display-only model reasoning (`ui.show_reasoning` also sets the default) |
| `Alt+E` | Open the reasoning-effort picker |
| `Esc` then `Esc` (idle) | Open rewind selection; see [Sessions](sessions.md#rewind) |

## Rewind selection

When rewind selection is open it owns the keyboard; the composer and transcript bindings are suspended until you answer it.

| Key | Action |
| --- | --- |
| `↑` / `k`, `↓` / `j` | Move between ordinary user prompts, starting on the most recent |
| `Enter` | Rewind to the highlighted prompt: drop that prompt and everything after it from the active conversation, and put the prompt text back in the composer |
| `Esc` | Cancel rewind and return to the dashboard |
| `Ctrl+C` | Keep its usual meaning (cancel running work or quit) and close rewind |

Rewind records a durable transition but does not undo file edits, delete the journal, or erase usage history; see [Sessions](sessions.md#rewind). It is refused while a turn is running, discovery is pending, a follow-up is queued, or the journal cannot be written.

## Pickers, dialogs, and drawers

- **Pickers** (model, resume, provider, reasoning): `↑`/`↓` select, `Enter` confirm, type to filter, `Esc` cancel. The session picker's title shows the delete control: press `Delete` (or `Ctrl+D`) once to arm, then `Delete`/`Ctrl+D` again to delete the highlighted session; `Esc` cancels the second press. A session that is currently active is refused with a warning.
- **Questions:** `↑`/`↓` select, `Enter` confirm, `1`-`4` choose an option where shown, `t` chooses "Type something", `Space` toggles multi-select, `Tab`/`→` moves to the next question, `←`/`Shift+Tab` goes back, and `Esc` backs out. In the question composer `Enter` submits and `Shift+Enter` inserts a newline.
- **Plan choice:** `↑`/`↓` select, `Enter` confirms, `1` implements here, `2` starts a new session, and `3`/`Esc` stays in plan mode.
- **Onboarding:** `↑`/`↓` move through the provider rows and the skip row; `Enter` starts sign-in or skips, `Esc` skips and records the choice. When reopened while already signed in, a `Continue with current sign-in` row appears first: `Enter` continues directly to model discovery while the provider rows remain selectable below. `Ctrl+C`/`Ctrl+D` quit. Reopen later with `/onboarding`.
- **Trust prompt:** `↑`/`↓` choose trust-and-remember, continue restricted for this run, or exit; `Enter` confirms; `Esc` continues restricted. Headless runs never prompt.
- **Activity drawers (`↓`, `/process`, `/agents`, `/tasks`, `/mcp`, `/usage`, `/swarm`):** `↑`/`↓` move, `Enter` open details, `Esc` back/close, `s` stop a selected running process or MCP server (with confirmation), `r` resume a stopped MCP server, `m` on an agent row prefill `@address`, `t` on `/usage` jumps to today, `[`/`]` move usage week, `Up`/`Down` scroll details. Board posts use `j`/`k` (or `↑`/`↓`), `g`/`G`, `p` filter, `f` follow, `Tab` switch feed/members, `Enter` open/read, `Esc` clears an active filter or closes, and `q` closes.
- **Rewind and overlays:** an overlay opened while rewind is active (for example a question) takes keys first; once it closes, rewind resumes.

The command palette (`?` or `/help`) lists every slash command with its group and shortcut, plus installed skills as `/skill:<name>`.
