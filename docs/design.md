# dx behavior contracts

For usage see the [README](../README.md), for settings see [Nix modules](nix-modules.md#options), and for development see [AGENTS.md](../AGENTS.md).

## D02 — Project root and configuration

The project root is the Git worktree root, or the launch directory outside Git. Shells start in the launch directory. Broken Git discovery, `/` as root, or a root that excludes the launch directory is an error.

**Instructions are a startup snapshot.** Walk from the launch directory up to the root, trying `AGENTS.md` before `CLAUDE.md` at each level. The first valid file wins, even if empty. Skip non-regular files and links outside the project. Load `$XDG_CONFIG_HOME/dx/AGENTS.md` separately. Each file is capped at 128 KiB. Children and resumed sessions use the launch snapshot.

**Configuration precedence**, highest first: CLI, environment, `--config`, project `.dx/config.toml`, user `$XDG_CONFIG_HOME/dx/config.toml`, system config (normally `/etc/xdg/dx/config.toml`), defaults. XDG roots must be absolute. Without a valid XDG or home fallback, dx skips user config and skills; missing state storage prevents startup.

**Trust applies to one canonical root and the SHA-256 of one config snapshot.** Editing the file requires a new decision. Trust never extends to subdirectories. `--trust-project` lasts one run. Headless runs never prompt; they warn and ignore restricted values. Revocation affects future checks.

System config and untrusted projects cannot:

- Choose the billing model or endpoint, redirect HTTP traffic, add skill roots, set a notification command, launch MCP servers, configure warming or compaction, or switch to coding mode.
- Raise child concurrency, spawns, wake permissions, swarm spend, output tokens, reasoning effort, shell output, or codemode timeout. They may tighten limits, disable more tools, deny more environment variables, or require plan mode.

`network.proxy` uses `--config` over a trusted project over user config. Only the winning value is validated. The default `env` honors standard proxy variables. Explicit HTTP(S) or SOCKS4/4a/5/5h URLs retain `NO_PROXY`; `direct` bypasses proxies. TLS uses bundled Mozilla roots, not host CAs. This covers provider, ChatGPT auth and remote MCP requests, not subprocesses, browsers or incoming callbacks. Credentialed plaintext MCP on literal loopback always goes direct.

## D04 — Interfaces

- `dx run` sends streamed text or versioned public JSONL events to stdout, diagnostics elsewhere. An unanswered question exits nonzero with `input_required`.
- Steering waits for the current step's tool calls. While busy, `Esc` interrupts only the coordinator; `Ctrl-C` also pauses members. If journal writes are blocked, either key pauses members.
- A presented plan neither changes mode nor authorizes execution. The current mode takes precedence over earlier conversation history.
- `/btw` uses a snapshot of the conversation. Its answer stays out of the main conversation.

## D05 — Providers

A model pin includes the route because identical model IDs can bill different accounts. Headless runs require a configured or saved pin. `provider.base_url` changes OpenRouter only.

A rejected request may be retried only for HTTP 429 or an OpenRouter 402 with `openrouter_in_flight_budget`, with a `Retry-After` delay in seconds of at most 120. Limit: five attempts. Never retry mid-stream failures.

Warming is opt-in and billable. Only the idle interactive root sends these requests. They run no tools, add no history and stop on input. A cache miss stops warming for the session.

## D06 — Tools and processes

- Each Bash call starts fresh. `cd` and `export` do not persist. Output truncation is reported.
- `edit_file` matches all replacements against the original. Ambiguous or overlapping edits fail without a partial write.
- An unavailable conditional tool is denied and the denial journaled before execution. Disabling a tool also removes it from child access.
- `codemode` uses the caller's permissions. It cannot recurse, ask questions, present plans, or call `agent_wait` or `process_wait`. Up to 32 call attempts are allowed, with up to eight concurrent reads. MCP reads may overlap only when both the server's plan policy and the tool's read-only hint allow it. Other calls run exclusively in submission order.
- Each nested call has its own durable intent and outcome. Cancellation, timeout or worker failure does not roll back earlier effects. A mode change stops new dispatches and lets started work finish within the original deadline.

## D07 — Autonomy and credentials

Coding mode runs without a sandbox or approval prompts. Writes can reach outside the project. A role with shell access is not read-only, even if file mutation tools are disabled.

Environment keys override saved credentials in owner-only `$XDG_STATE_HOME/dx/auth.json`. Keep credentials out of config, logs, journals and Nix inputs. MCP configuration names environment variables, never their values.

Shells strip `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `OPENAI_API_KEY` and configured MCP credential variables. Provider keys cannot be passed through MCP `pass_env`. Local servers receive only their configured extras in coding mode and none in plan mode. Filtering reduces accidental leaks; it does not isolate secrets.

## D08 — Plan mode

The policy gate blocks mutating tools. Bubblewrap runs shells and local MCP servers with host mounts read-only, private disposable scratch space, and no network or host sockets. If any required protection is unavailable, the command fails rather than running unsandboxed.

**Reads are not confined to the project.** Commands can read host files, including SSH keys, cloud credentials and `auth.json`. The sandbox does not protect data sent to a provider. dx still writes its own session state.

## D10 — MCP

- Configure either a local `command` or a remote Streamable HTTP `url`, never both. Only servers marked `plan = "read-only"` run in plan mode. For remote servers this is a trust decision: dx cannot prevent side effects.
- By default `tool_search` searches eligible tools locally. Matches become available to that agent on the next request. Discovery and read-only hints do not grant permission.
- Switching modes replaces server connections. Plan mode can never use a local server started directly in coding mode. If dx cannot confirm local shutdown, the mode stays unchanged and retired tools stay unavailable.
- A live swarm or a working child using the affected servers blocks switching. A managed coding process blocks entry into plan mode. Switching does not contain programs previously launched in coding mode.

## D11 — Sessions, context, usage

Private, append-only journals under `$XDG_STATE_HOME/dx/sessions` can contain sensitive data. The first record creates the journal. A torn final record is recoverable; earlier corruption is reported. Concurrent writers are excluded.

**Never replay an uncertain action.** Record intent before dispatch and outcome before returning the result. If the outcome is missing, report it as unknown. Resume restores interrupted members as paused and does not restart their turns.

`recall` searches earlier sessions' user prompts and assistant text, excluding tool calls, skill wrappers and the current session.

Context estimates start with the latest reported usage and account for later messages and changed prompts or schemas. `agent.context_limit` overrides catalog metadata. Compaction reserves room for output; a configured percentage can trigger it earlier, never later. An exact route and model override the global percentage. Without a safe cut, dx skips compaction. Otherwise the summary costs a model request, even if the turn later fails.

## D12 — Skills

First match wins: project `.dx/skills`, project `.agents/skills`, user skills, system skills, then `skills.paths` in order. Collisions warn. Descriptions load first; full instructions load on demand.

`.agents/skills` is discovery-only. Entries must stay inside the project; dx neither installs there nor adds a sandbox mount for it. Installs and updates are explicit and never replace Nix-managed links.

## D13 — Tasks, members, and swarms

Tasks track dependencies, not ownership. A member can sleep between turns without spending tokens. Steering wakes it; switching sessions pauses it. Cancelling a turn does not undo its effects.

- A configured role replaces the built-in role of the same name. An entry can adjust the role's tools, but cannot exceed the parent's permissions. Children cannot delegate, manage members, ask the user questions or present plans. They retain their spawn mode and sandbox across parent mode changes.
- Swarm members also receive board tools. Every member can read every post; addressing controls notification, not privacy. Notices escape markup and truncate each post at 8,000 bytes. A crash before the turn's read cursor is saved can repeat a notice, never the interrupted turn.
- A live swarm keeps its mode across resume and plan handoff. Plan swarms can investigate but cannot create or land worktrees.
- The budget counts coordinator and member requests since swarm start. Missing prices count as zero with a warning. Exhaustion pauses work at step boundaries, not mid-tool. Raising the budget wakes nobody; it cannot be lowered below recorded spend.

## D14 — Worktrees

Shared workspaces allow conflicting writes. Isolated spawns require a usable Git commit and a clean checkout, including untracked files. Failure never falls back to shared access. Outside a swarm, dx reports and preserves the branch and worktree for manual integration.

Inside a swarm, isolated members branch from a separate integration branch. Only a member with its own worktree can `swarm_land`. This commits all its changes, rebases onto the integration tip and fast-forwards the integration branch, not the user's checkout. A dirty integration tree blocks landing. A conflict aborts the rebase and preserves the member branch.

`isolation = "integration"` places a member directly in the integration checkout. A verifier there can modify the very work it reviews.

## D16 — Guarantees and limits

| Enforced | Not guaranteed |
| --- | --- |
| Project authority requires trust for the exact config. | Coding commands are not confined to the project. |
| Planning blocks local tool writes and fails closed. | Host reads and remote MCP side effects are not prevented. |
| Interrupted actions and member turns are not replayed. | Their effects may be unknown; board notices can repeat. |
| Children inherit policy. Swarm landings stay in dx worktrees. | Shared and integration workspaces do not isolate writers. |
| Budget exhaustion stops new steps. | One step per working member can overshoot. Unreported costs make recorded spend a lower bound. |
