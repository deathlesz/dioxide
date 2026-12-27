# Features and reference

[Usage](../README.md) · [Configuration](configuration.md) · [Sandboxing](sandboxing.md) · [Behavior](design.md) · [Architecture](architecture.md)

Deeper material on skills, MCP, codemode, compaction, subagents, and swarms lives here. The normative behavior contract is [design.md](design.md); the complete TOML schema is [configuration.md](configuration.md).

## Skills

Put `SKILL.md` in a named directory under `.dx/skills` or `$XDG_CONFIG_HOME/dx/skills`. Installed skills appear as `/skill:<name>` in the command palette and composer suggestions. Run `/skill:<name> [value]` and the value replaces `$ARGUMENTS` in the skill body. A skill with no `$ARGUMENTS` placeholder rejects a value.

Discovery order, first match wins: project `.dx/skills`, project `.agents/skills`, user `$XDG_CONFIG_HOME/dx/skills`, system `/etc/xdg/dx/skills`, then `skills.paths` in order. Duplicate names warn. `.agents/skills` entries must stay inside the project; dx reads them but never installs there or replaces Nix-managed links, and refuses symlinks pointing outside the project. dx loads descriptions first and full instructions on demand. `skills.paths` is authority-bearing: only user config, `--config`, or a trusted project may contribute it.

```bash
dx skills list
dx skills list --json
dx skills install owner/repo --name review --project
dx skills update review
```

`dx skills install` clones a Git repository (or path) and records the resolved commit; `--subdir`, `--name`, `--rev`, and `--project` control placement. `dx skills update <name>` moves an installed skill to the recorded revision or default branch, or `--rev REV`. For Nix module skills see [Nix](nix.md#pinned-skills); for repository-agent skills see [AGENTS.md](../AGENTS.md).

## MCP

Configure servers under `[mcp.servers.<name>]` in user config, `--config`, or a trusted project. Choose exactly one transport:

- **Local:** `command` (program and arguments), optional `cwd` relative to the project root unless absolute, and `pass_env` (variable names; `PATH`, `HOME`, `TMPDIR` are available by default, and a listed unset variable is an error). Local servers start at launch and their tools are exposed as `mcp__server__tool`.
- **Remote:** `url` (Streamable HTTP endpoint), optional `bearer_token_env` (variable name) and `headers` (header name → variable name).

```toml
[mcp.servers.linear]
url = "https://mcp.linear.app/mcp"
bearer_token_env = "LINEAR_TOKEN"   # env var name, never the token
# plan = "read-only"                # only for a trusted read-only server
```

`/mcp` lists server state and tools; the activity drawer can stop and resume servers. Servers start concurrently with `mcp.startup_timeout_ms` (default 12000 ms) per server. By default, `tools.lazy_mcp = true` defers MCP tool schemas until `tool_search`; set `tools.lazy_mcp = false` in user config or `--config` to send them up front (system and project config cannot set it). A server marked `plan = "mutating"` (the default) is unavailable in plan mode; `plan = "read-only"` allows it and local planning servers get the Bubblewrap sandbox with no `pass_env`. Remote servers enforce their own behavior, so a read-only label cannot prevent side effects. Credential variable names cannot use provider credential variables, and variables named in server config are automatically added to shell denials. `dx doctor` starts configured servers in coding mode to check them (sanitized errors; no raw response bodies) and stops them before returning. `dx acp` can also accept stdio MCP servers from the editor on session setup when the project is trusted; those servers are ephemeral and unavailable in plan mode. See [ACP](acp.md) and [Behavior D10](design.md#d10--mcp).

## Codemode

Codemode lets the model combine tool calls in one sandboxed JavaScript script through the static `dx-codemode-worker` companion. Nested calls inherit the caller's permissions and mode; plan mode runs the worker in the empty-root sandbox. `tools.disabled = ["codemode"]` disables it. Without Bubblewrap or the worker, direct tools remain available. Details and diagnostics: [Sandboxing](sandboxing.md#codemode); behavior: [D06](design.md#d06--tools-and-processes).

## Compaction

dx summarizes older messages to make room for a reply. Summarizing costs a model request, even if the turn later fails. Use `/compact` to compact the root conversation (or the viewed member's conversation) immediately, ignoring the trigger, or configure earlier automatic compaction globally or per model:

```toml
[agent.compaction]
threshold_percent = 80           # start once ~80% of the window is estimated in use

[agent.compaction.models]
"opencode-go:deepseek-v4.1-flash" = 70
"openrouter:deepseek/deepseek-v4.1-flash" = 100
```

`threshold_percent` can only move automatic compaction earlier than the built-in reserve trigger; `100` cancels the earlier global trigger, not compaction itself. Per-model keys must be canonical pins; same model id on another route does not match, and a per-model percentage only moves compaction earlier. `agent.compaction` is stripped from restricted layers. `/compact` is refused when no model is selected and cancels the target turn first. On context overflow, dx tries to compact at a safe boundary or halve the output budget, at most twice per turn, without replaying completed tools. See [Configuration](configuration.md#agentcompaction) and [Behavior D11](design.md#d11--sessions-context-and-usage).

## Subagents

`spawn_agents` starts child members with their own conversation contexts, tools, and journals. They keep their starting mode, sleep between turns, and report back through notices rather than interrupting the parent turn. `/agents` browses them; selecting a member shows its transcript, and `m` prefills `@address` to steer it. Children cannot delegate, manage members, ask the user, or present plans. `tools.disabled` and parent restrictions limit inherited tools; child roles can never gain tools the parent lacks.

Configure enabled/limits (`agents.enabled`, `max_concurrent`, `max_spawns_per_turn`, `wake_on_finish`, `worktree_root`, `shared_target_dir`) and override roles under `[agents.roles.<name>]` in user, system, or project config. Untrusted projects and system config may set these ordinary settings and roles within the [restricted-layer limits](configuration.md#trust-and-restricted-layers); authority keys still require user config, an explicit `--config` file, or a trusted project:

```toml
[agents.roles.reader]
instructions = "Read the requested files and summarize them."
tools = ["read_file", "recall"]     # or signed edits like ["+read_file", "-bash"]
isolation = "shared"               # shared|none, worktree|isolated, integration (swarm only)
```

Built-in roles are `general`, `researcher`, `reviewer`, `architect`, `verifier`, and `implementer`; a configured role with the same name replaces the built-in. Isolation `worktree` (alias `isolated`) requires a Git commit and never falls back to shared access; the child starts at committed `HEAD`, leaving uncommitted parent changes behind. Unrecognized isolation values warn and fall back to shared. See [Configuration](configuration.md#agents), [Behavior D13](design.md#d13--tasks-members-and-swarms), and [D14](design.md#d14--worktrees).

## Swarms

In the TUI, start a swarm of members cooperating on a board:

```text
/swarm audit the retry path and fix what it finds
/swarm --budget 5 audit the retry path
/swarm board
/swarm budget 3.50
/swarm status
/swarm finish
```

`swarm.budget_usd` (default `"5"`) covers coordinator and member model requests since swarm start; exhaustion pauses working members, and restricted layers can lower it but not raise it. Members share a board; `swarm_land` commits a member's changes, rebases onto the separate integration branch, and fast-forwards that integration branch—it does not update your checkout. A dirty integration tree blocks landing and a conflict aborts the rebase while preserving the member branch. A live swarm locks the mode; finish it with `/swarm finish` before switching modes. Swarms need the terminal interface: `dx run` refuses `/swarm` commands and active-swarm resume with exit code 2 and terminal-interface guidance. Outside a swarm, isolated worktrees are left for manual integration. Full behavior: [D13](design.md#d13--tasks-members-and-swarms) and [D14](design.md#d14--worktrees); costs and budget schema in [Configuration](configuration.md#swarm).

## Outbound HTTP proxy

Set `network.proxy` to `"env"` (default), `"direct"` (ignore proxy variables), or a credential-free HTTP(S) or SOCKS4/4a/5/5h URL. Explicit proxies still honor `NO_PROXY`. This applies to providers, ChatGPT sign-in, and remote MCP — not shell commands. `network.proxy` is stripped from untrusted project and system config; a trusted project may set it. See [Configuration](configuration.md#network) and [Behavior D02](design.md#d02--project-root-and-configuration).
