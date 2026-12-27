# How dx behaves

[Usage](../README.md) · [Architecture](architecture.md) · [Configuration](configuration.md) · [Nix](nix.md#options) · [Development](../AGENTS.md)

## D02 — Project root and configuration

The project root is the Git worktree root, or the launch directory outside Git. Shells start in the launch directory. dx rejects broken Git discovery, `/` as root and roots that exclude the launch directory.

At startup, dx walks from the launch directory to the root, trying `AGENTS.md` before `CLAUDE.md` at each level. The first regular file wins, even if empty. Links outside the project don't count. dx also reads `$XDG_CONFIG_HOME/dx/AGENTS.md`. Each file is capped at 128 KiB. Children and resumed sessions use the startup instructions.

Settings take precedence in this order: CLI, environment, `--config`, project, user, system, defaults. XDG paths must be absolute. Without a usable XDG or home directory, dx skips user config and skills. It needs writable state storage to start a session.

Trust covers one canonical project root and the exact bytes of its config. Editing the file requires a new decision. `--trust-project` trusts the project's configuration for this invocation only; use only with projects you trust; the decision is not saved. Headless runs warn and ignore restricted values rather than prompting.

A trusted project may apply `provider.model`, `network.proxy`, `provider.litellm_base_url`, `ui.notify_command`, `skills.paths`, `mcp.servers`, `agent.compaction`, `warming` settings other than `enabled = false` alone, `agent.mode = "coding"`, any explicit `agent.max_output_tokens`, raises above lower/default limits (`agent.reasoning_effort`, `shell.max_output_bytes`, `tools.codemode_timeout_ms`, `agents.max_concurrent`, `agents.max_spawns_per_turn`, `swarm.budget_usd`), and re-enable `agents.enabled` or `agents.wake_on_finish` after a lower layer disabled them.

System and untrusted project config can't grant those authority-bearing settings: they can't choose the billing model, proxy, notification command, skill paths, MCP servers, compaction, warming beyond turning it off, or coding mode, nor raise limits or re-enable agents/wake-ups disabled by a lower layer; only the LiteLLM gateway URL (`provider.litellm_base_url`) is allowed from system config and trusted project config. They may still set ordinary project settings: `agent.system_prompt_extra`, `agents.roles`, `agent.models`, `agents.worktree_root`, `agents.shared_target_dir`, `agent.max_steps`, `agent.context_limit`, `agent.context_limit_fallback`, `provider.catalog_timeout_ms`, `shell.default_timeout_ms`, `mcp.startup_timeout_ms`, UI preferences, `shell.notify_on_exit`, plan mode, tool denials, additive `shell.deny_env` entries, turning agents/warming/wake-ups off, and lowering limits. System config can set plan mode only as a lower-priority default, which user config, `--config`, the environment or CLI can override; an untrusted project can set plan mode. Only user config and `--config` can set `tools.lazy_mcp`. See [Configuration](configuration.md#trust-and-restricted-layers) for the complete restriction table. The active decision is visible in `dx config show` (a `trust:` line and source labels), `dx config validate`, and `dx doctor`'s trust check; `dx trust list` lists recorded projects and `dx trust revoke [path]` revokes trust effective on the next run.

`network.proxy` applies to providers, ChatGPT auth and remote MCP, not subprocesses or browsers. An explicit proxy still honors `NO_PROXY`; `direct` ignores proxy variables. Credentialed plaintext MCP on literal loopback goes direct. TLS uses bundled Mozilla roots.

## D04 — Interfaces

- `dx run` writes text or versioned JSONL (`v: 1`, one event object per line) to stdout and diagnostics to stderr. Startup/preflight failures (missing model, missing selected-route credentials, unknown skill, `/swarm`, invalid usage) leave stdout empty, write one `dx: ...` stderr line, exit 2, and create no new session (a resumed journal is left unchanged). Mid-turn failures write one `error:` stdout line or one JSONL `error` event, leave stderr empty, exit 1, and retain the prompt and failed model attempt in history with no invented assistant message. An unanswered question ends the run with `input_required` and exit 3; ordinary children work. `/swarm` and active-swarm resume require the TUI; finish the swarm there before resuming headlessly (refused with exit 2 and terminal guidance). Noninteractive tracing defaults to error level, while startup configuration/trust/instruction/skill warnings print directly and the TUI warns when the planning sandbox is unavailable; ANSI is enabled only for a terminal stderr without `NO_COLOR`.
- `dx doctor` checks sandbox, codemode, credentials, terminal, config, trust and MCP independently in that order. The sandbox probe verifies project reads, scratch writes, and rejection of host writes under the same mounts production planning uses (including projects under `/tmp`/`/var/tmp`). Codemode is checked separately whenever Bubblewrap discovery/launch succeeds, even when the planning probe fails or times out: worker discovery and file validation, protocol handshake compatibility, and a trivial sandboxed worker operation; a missing worker is WARN (`missing_worker`) while unusable/incompatible/failed workers are FAIL. Credentials are checked for the selected route (configured pin, or authenticated remembered TUI fallback when no model is configured): an authenticated route passes with only configured providers summarized, a missing selected route fails with guidance, and with no selected model the check fails when none exist, passes when all four routes exist, and otherwise warns `missing optional provider credentials: ...`. Terminal support distinguishes headless from interactive warnings. Config reports canonical model/route and distinct remembered TUI fallback fields. Doctor is read-only for dx state (no `auth.json`/`trust.json` writes, no credential refresh) and reports the active trust decision, required keys, and config hash. It can start configured MCP servers in coding mode and stops them before returning. `--json` emits `{schema_version: 1, ok, checks}`. Exit codes: 0 for pass, warning or skip; 1 for a failed check; 2 for usage errors.
- `dx config` provides offline `show`, `path`, `validate`, `edit`, `init`, `set`, and `unset`. `show` prints every effective setting with its value and source (`CLI`, `environment`, `explicit file`, `trusted project`, `project (untrusted)`, `user`, `system`, `stored`, `default`), `<redacted>` credentials with sources, a trust line, and ignored restricted settings/warnings without echoing values; shown keys are bounded and keys and values are terminal-safe. `set`/`unset` edit scalar user settings atomically, preserve comments/line endings, validate before writing, and reject collection/map keys. `config show`/`validate` use recorded or `--trust-project` decisions and never prompt. `config edit` checks `$VISUAL`/`$EDITOR` before creating the file.
- `dx sessions` lists saved sessions with a prompt. It aligns columns on terminals and keeps tab-separated output when piped. `dx config show` likewise aligns terminal output only. `prune` skips unlisted sessions, including promptless and attachment-only directories; use `dx sessions delete <id>` for explicit removal. `show` renders Markdown with terminal control characters escaped, and `show`/`export` render Markdown or JSON (`schema_version: 1`, explicit `--format` wins over `--json`) and warn on stderr that exports contain full sensitive transcripts (prompts, replies, reasoning, tool arguments/output, file contents, attachment paths, continuation state). `delete` and `prune` confirm on a terminal and require `--yes` otherwise; active sessions are refused/skipped, and unsafe or corrupt session storage is rejected or left untouched with warnings. `--continue` resolves the newest saved session for the current project (exit 1 when none; conflicts with `--resume`). Normal/signal TUI exit prints `To resume this session: dx --resume <id>` when resumable; headless runs never print it. Neither deleting nor pruning sessions removes historical usage records; `dx usage --rebuild` recalculates from surviving journals.
- `dx` generates Bash/Zsh/Fish completions via `dx completions <shell>` (alias `completion`) without touching state or config. `--version` supports `--verbose`/`-v` (only with `--version`) reporting build revision (Git commit or builder-supplied `DX_BUILD_REVISION`, `unknown` if absent), architecture, worker path/status, and sandbox availability without starting a session. Global options (`--config`, `--log`, `--resume`, `--continue`, `--mode`, `--model`, `--trust-project`) are scoped in subcommand `--help` and generated completions so each command shows only the options that affect it.
- TUI first-run onboarding opens only on an unconfigured interactive launch (no credential, no configured model, no recorded answer) and never on resumed sessions or noninteractive launches. It offers ChatGPT, OpenRouter, OpenCode Go, LiteLLM, and a skip row; when reopened while already authenticated, it adds `Continue with current sign-in` first so model discovery does not require signing in again while provider choices remain available. `Esc` skips (showing a `/onboarding` reopening hint); after authentication it discovers models, opens the model picker, waits for the runtime to accept and record the selected default in `last_model.json`, and closes to the composer. If discovery fails or returns no models, `R` retries without signing in again; `Enter` or `Esc` skips. A failed default selection keeps setup open with the picker restored and does not record completion. Skipped/completed status is stored owner-only in `onboarding.json`; `/onboarding` reopens setup, and interactive `Esc`/`Ctrl+C`/`Ctrl+D` always leave a way out.
- Steering waits for current tool calls. During a turn, `Esc` interrupts the coordinator; `Ctrl-C` also pauses members. If journal writes are blocked, either key pauses members. `Ctrl+Q` queues a follow-up; `Alt+Up` dequeues it.
- `/btw` answers from a snapshot without adding the answer to the conversation. `/fork` copies the active conversation, journal and referenced images into an independent session. Finish pending work first. `/compact` summarizes older context in the root conversation, or in the viewed member's own conversation, immediately, ignoring the automatic threshold. It cancels the target's running turn first; input, notices and member wakes wait for the pass to finish. It is refused when no model is selected.
- To rewind, press `Esc` twice while idle with no draft/overlay consuming it, select a prompt with `↑`/`↓` (or `k`/`j`) and press `Enter`; `Esc` cancels. The prompt and subsequent messages leave the active conversation, and the prompt text returns to the composer; dropped images are removed. The journal and usage history remain, and the rewind record is durable. Rewind doesn't undo file edits or side effects, and is refused while a turn is running, discovery is pending, follow-ups are queued, or journal writes are blocked. Rewind is TUI-only.
- On `SIGHUP`, `SIGINT` or `SIGTERM`, dx cancels work, pauses members, stops managed processes, closes MCP connections and syncs the journal. Exit codes are 129, 130 and 143 respectively. A stalled stdout reader can miss final notices.

## D05 — Providers

A model pin includes its billing route. The LiteLLM gateway URL is not part of a pin: it resolves from `LITELLM_BASE_URL`, a URL saved by `dx login litellm`, `provider.litellm_base_url`, then the `http://localhost:4000/v1` default.

A request can take up to five attempts. Retryable responses include 429, 500, 502, 503, 504, 529 and OpenRouter's `openrouter_in_flight_budget` 402. dx honors `Retry-After` seconds up to 120; longer waits fail. Without a usable delay, transient 429 and 5xx responses use randomized exponential backoff capped at 30 seconds. Exhausted credit and policy refusals aren't transient.

After a stream failure, a retry must reproduce any text and reasoning already delivered. dx suppresses that prefix and stops on a mismatch. Once a stream delivers a tool call, finish reason, usage or continuation state, dx won't replay it. OpenCode Go returns streamed reasoning as continuation state on tool-call responses and replays it as `reasoning_content` for the same route and model. **Retries can incur additional charges.**

Optional warming sends billable requests while the interactive session is idle. They use no tools and add no history. Input interrupts warming; a cache miss stops it for the session.

## D06 — Tools and processes

Each Bash call starts fresh. Background processes survive turns and session switches, not app exit. Output stays in a bounded memory buffer. Read it with `/process`, `process_output` or `process_wait`. Progress isn't journaled. A natural exit records a notice with up to 2 KiB of output. A background Bash call may carry a short display name while keeping its stable process id and original command.

`edit_file` matches all replacements against the original. Ambiguous or overlapping edits fail without writing.

`codemode` uses the caller's permissions. It can't recurse, ask questions, present plans or call `agent_wait` or `process_wait`. A script gets 32 call attempts and up to eight concurrent reads. MCP reads can overlap only if both server policy and tool hints allow it. Other calls run exclusively in submission order.

Each nested call records its own intent and outcome. Cancellation, timeout and worker failure don't roll back earlier effects. A mode change blocks new calls while started calls finish within the original deadline.

## D07 — Autonomy and credentials

Coding mode runs without approval prompts or a shell sandbox. Commands can write outside the project, read any file the user can read (including credentials and session data), and use the network. Removing file-editing tools doesn't make a shell read-only. Only explicit user input switches modes.

Environment keys override saved credentials in owner-only `$XDG_STATE_HOME/dx/auth.json`. Shells strip `LITELLM_API_KEY`, `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `OPENAI_API_KEY` and configured MCP credential variables. MCP `pass_env` can't forward provider keys. Filtering doesn't prevent a command from reading credentials on disk. Missing credentials for the selected route never fall back to another route. `dx login` reads masked input and never puts keys in TOML, logs, or argv; `dx logout <provider>` removes only that route's saved credential (and LiteLLM's saved URL), leaving environment variables and provider-side access untouched. The active project trust decision and its consequences are documented in [Configuration](configuration.md#trust-and-restricted-layers).

## D08 — Plan mode

Presenting a plan neither changes mode nor authorizes execution. Plan mode blocks mutating tools. Bubblewrap gives shells and local MCP servers read-only host mounts, disposable scratch space in `/tmp` or `/var/tmp`, and no network or host sockets. If sandbox setup fails, dx refuses to run the command. `DX_SANDBOX=disabled` disables sandbox discovery; plan-mode shell/codemode then fails closed rather than running unsandboxed. Bubblewrap requires Linux with unprivileged user namespaces (Docker/AppArmor defaults may block it).

**Reads aren't limited to the project.** Commands can read SSH keys, cloud credentials and `auth.json`. The sandbox doesn't stop data from reaching a provider. dx still writes session state.

## D10 — MCP

Choose a local `command` or a remote Streamable HTTP `url`. Only servers marked `plan = "read-only"` run in plan mode. Local planning servers get no `pass_env`. Remote servers enforce their own behavior; a read-only label can't prevent side effects.

`tool_search` exposes matching schemas on the next request without changing permissions. Mode changes replace connections. If local shutdown can't be confirmed, the mode stays unchanged and retired tools stay unavailable. A live swarm, a working child using affected servers or a managed coding process can block a switch. Switching doesn't sandbox programs already running.

Remote calls use the tool timeout. A cancelled in-flight call has an indeterminate outcome and isn't replayed.

## D11 — Sessions, context and usage

Journals under `$XDG_STATE_HOME/dx/sessions` can contain sensitive data. Display-only reasoning is saved for replay. Providers that require prior thinking on tool-call turns receive it back as continuation state only for the route and model that produced it. `recall` searches earlier sessions' prompts and assistant text, excluding tool calls, skill wrappers and the current session. Exports (`show`/`export`) contain prompts, replies, reasoning, tool arguments/output, file contents, attachment paths and continuation state, and always warn on stderr.

Only one writer can hold a journal. Root and child journals have a 128 MiB load limit and don't rotate automatically. A torn final record can be repaired; a broken header or earlier corruption prevents loading. Session reads and deletes validate ids and reject symlinked directories/journals and non-regular journals instead of following or removing targets; `prune` deletes only listing-visible, prompt-bearing sessions whose newest message is older than the cutoff (default 30 days), skips active sessions, and warns and leaves damaged/unsafe storage untouched. Deleting or pruning does not rewrite the usage ledger; `usage --rebuild` projects totals from surviving journals.

`--continue` resolves the newest saved session for the current project (no saved session exits 1; conflicts with `--resume`), while `--resume <id>` selects one explicitly. TUI `/resume` opens the picker; its Delete/Ctrl+D control requires a second press and refuses active sessions. TUI exit prints `To resume this session: dx --resume <id>` for resumable sessions; headless output stays script-clean.

Before dispatch, dx records intent. It records the outcome before returning the result. Missing outcomes stay unknown. Resume pauses interrupted members rather than replaying their work.

Context estimates use reported usage and subsequent changes to messages, prompts and tool schemas. `agent.context_limit` overrides the catalog. Compaction reserves space for the reply. A per-model percentage overrides the global trigger and can only move compaction earlier. Summarizing costs a request, even if the turn later fails. A `Compacting…` status is shown while manual or automatic compaction runs.

On context overflow, dx tries to compact at a safe boundary or halve the output budget, at most twice per turn. It doesn't replay completed tools. If the request still won't fit, the turn fails.

## D12 — Skills

First match wins: project `.dx/skills`, project `.agents/skills`, user, system, then `skills.paths` in order. Duplicate names warn. dx loads descriptions first and instructions on demand. `/skill:<name> [value]` replaces every `$ARGUMENTS` in the body; the value is optional, and a skill without a placeholder rejects a value.

`.agents/skills` entries must stay inside the project. dx doesn't install there or replace Nix-managed links.

## D13 — Tasks, members and swarms

Tasks track dependencies. Steering wakes a sleeping member; switching sessions pauses it. Children keep their starting mode. A configured role replaces the built-in role of the same name but can't exceed the parent's tools. Children can't delegate, manage members, question the user or present plans.

Every member can read every board post. Addressing controls notification, not privacy. Notices truncate posts at 8,000 bytes. After a crash, a notice can repeat if its read cursor wasn't saved.

A live swarm keeps its mode. Plan swarms can't create or land worktrees. The budget counts coordinator and member requests since swarm start. Missing prices count as zero with a warning. Work pauses between steps, so concurrent steps can overshoot. Raising the budget doesn't wake members.

Members can carry descriptive names while keeping stable ids. Removed members leave live rosters and selection, but stay in history. A user or member prose mention wakes addressed sleeping members once; code spans, fenced blocks and file paths do not address anyone. Plain text in a member view addresses that member, shown as a muted non-editable `@name` prefix; a leading address overrides it, and mentions inside the body also notify their recipients.

## D14 — Worktrees

Isolated spawns require a Git commit and never fall back to shared access. New worktrees, standalone or the swarm's integration branch, start at committed `HEAD`; staged, unstaged, untracked and ignored parent changes stay in the parent. Outside a swarm, dx leaves the branch and worktree for manual integration.

In a swarm, `swarm_land` commits a member's changes, rebases onto the integration tip and fast-forwards the integration branch, not your checkout. A dirty integration tree blocks landing. A conflict aborts the rebase and preserves the member branch.

`isolation = "integration"` puts the member directly in the integration checkout. A reviewer there can change the work under review. Shared workspaces also allow conflicting writes.
