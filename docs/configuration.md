# Configuration

[Usage](../README.md) · [Behavior](design.md#d02--project-root-and-configuration) · [Nix options](nix.md#options) · [Developing](../AGENTS.md)

dx reads TOML. Nix users can set the same settings through the Nix modules; see [Nix](nix.md#options). Credentials are never TOML values — use `dx login`, environment variables, or the owner-only `$XDG_STATE_HOME/dx/auth.json`.

## Precedence and files

Highest priority first:

1. CLI flags: `--model`, `--mode`, and `dx run --max-steps`.
2. Environment: `DX_MODEL`, `DX_MODE`.
3. Explicit `--config <path>`.
4. Project config: `<project-root>/.dx/config.toml`.
5. User config: `$XDG_CONFIG_HOME/dx/config.toml` (fallback `~/.config/dx/config.toml`).
6. System config: first existing `<dir>/dx/config.toml` from absolute entries of `XDG_CONFIG_DIRS` (default `/etc/xdg`).
7. Built-in defaults.

Missing keys do not override lower layers. A missing explicit `--config` file is skipped. Unknown top-level sections warn; unknown keys inside a known section are ignored; wrong types are errors.

Project root is the canonical Git top-level, or the canonical launch directory outside Git. Git discovery failures, `/` as root, and a root that does not contain the launch directory are errors.

Within a layer:

- `agent.models` replaces the lower map when non-empty.
- `agent.compaction.models`, `agents.roles`, and `mcp.servers` merge by key; a higher definition replaces the same key whole.
- `skills.paths` replaces when non-empty. `skills.active` replaces whenever specified, including `[]`.
- `warming` merges field by field.
- `tools.disabled` and `shell.deny_env` from restricted layers only add denials; trusted layers replace with their non-empty lists.

## Trust and restricted layers

System config and untrusted project config may not grant authority. Restricted layers may not:

- set `provider.model`, `provider.litellm_base_url` (untrusted project only; system may set it as a lower-priority default), `network.proxy`, `ui.notify_command`, `skills.paths`, `skills.active`, or `mcp.servers`;
- set `agent.compaction` or `warming` settings other than `warming.enabled = false` alone;
- switch to `agent.mode = "coding"` (they may set `"plan"`), or raise `agent.max_output_tokens` (an explicit value is rejected when no lower layer sets one; lowering an explicit lower-layer budget is allowed), `agent.reasoning_effort`, `shell.max_output_bytes`, `tools.codemode_timeout_ms`, `agents.max_concurrent`, `agents.max_spawns_per_turn`, or `swarm.budget_usd` above lower/default values;
- re-enable `agents.enabled` or `agents.wake_on_finish` when a lower layer disabled them;
- set `tools.lazy_mcp` (ignored from system and all project config).

They may still set ordinary settings: `agent.system_prompt_extra`, `agents.roles` (instructions, role tools within parent limits, and isolation), `agent.models`, `agents.worktree_root`, `agents.shared_target_dir`, `agents.max_depth` (ignored), `agent.max_steps`, `agent.context_limit`, `agent.context_limit_fallback`, `provider.catalog_timeout_ms`, `shell.default_timeout_ms`, `mcp.startup_timeout_ms`, `ui.max_image_encoded_bytes`, `ui.mouse`, `ui.show_reasoning`, `ui.notifications`, `shell.notify_on_exit`, `agent.mode = "plan"`, `tools.disabled`, additive `shell.deny_env` entries, turning agents/warming/wake-ups off, and lowering bounded limits. `provider.litellm_base_url` is accepted from system and trusted project config; `ui.notify_command`, `mcp.servers`, `skills.paths`, `skills.active`, and rival authority settings are stripped with warnings. `tools.disabled = []` or `shell.deny_env = []` does not re-enable anything denied by a lower layer.

A project config asks for trust when it sets `provider.model`, `provider.litellm_base_url`, `network.proxy`, `ui.notify_command`, `skills.paths`, `skills.active`, `mcp.servers`, `agent.compaction`, `warming` settings other than `enabled = false` alone, `agent.mode = "coding"`, `agent.max_output_tokens` (even when it only lowers a lower-layer budget), re-enables `agents.enabled` or `agents.wake_on_finish` after a lower layer disabled them, or raises `agent.reasoning_effort`, `shell.max_output_bytes`, `tools.codemode_timeout_ms`, `agents.max_concurrent`, `agents.max_spawns_per_turn`, or `swarm.budget_usd` above lower/default values. Interactive TUI prompts once; headless runs warn and ignore restricted values rather than prompting. Trust is recorded per canonical project root in owner-only `$XDG_STATE_HOME/dx/trust.json`, bound to the SHA-256 of the exact project config bytes; changing the file invalidates trust. `--trust-project` trusts the project's configuration for this invocation only — use only with projects you trust; the decision is not saved. `dx acp` warns and ignores restricted project values in the same way, and requires a trusted project for editor-supplied MCP servers; see [ACP](acp.md).

Check the active decision without prompting: `dx config show` prints a `trust:` line and labels each source, `dx config validate` prints the trust line and warnings, and `dx doctor` reports the trust check (state, config hash, required keys, one-run grant, effective state). `dx trust list` lists recorded projects; `dx trust revoke [path]` removes that project's decision for the next run. A malformed `trust.json` is reported rather than silently replaced; delete it to start over.

## Paths and environment

- `$XDG_CONFIG_HOME` / `$XDG_CONFIG_DIRS`: config and skills roots. XDG values must be absolute; otherwise dx falls back to an absolute `$HOME` suffix or skips the layer.
- `$XDG_STATE_HOME/dx` (fallback `$HOME/.local/state/dx`): `sessions/`, `usage/`, `worktrees/`, `logs/dx.log`, `auth.json`, `trust.json`, `last_model.json`, `onboarding.json`.
- `$XDG_CACHE_HOME/dx/catalog` (fallback `$HOME/.cache/dx`): model catalog cache.
- `DX_MODEL`, `DX_MODE`, `DX_LOG`: environment overrides for model, mode, and log level.
- `LITELLM_BASE_URL`: outranks the URL saved by `dx login litellm`, then `provider.litellm_base_url`.
- `LITELLM_API_KEY`, `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`: override saved API keys.
- Proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, lowercase forms, `NO_PROXY`) apply when `network.proxy = "env"`; explicit proxies still honor `NO_PROXY`.

Project instructions come from `AGENTS.md` then `CLAUDE.md` walking from launch directory to root; the first regular file wins. User instructions are `$XDG_CONFIG_HOME/dx/AGENTS.md`. Both are capped at 128 KiB. Skill roots, highest first: `<project>/.dx/skills`, `<project>/.agents/skills`, user `$XDG_CONFIG_HOME/dx/skills`, system `/etc/xdg/dx/skills`, then `skills.paths` in order.

## Managing configuration

These commands work offline. `dx config show` and `dx config validate` use the recorded project trust decision or `--trust-project`; they never prompt.

- `dx config show` prints every effective setting with its value and source: `CLI`, `environment`, `explicit file`, `trusted project`, `project (untrusted)`, `user`, `system`, `stored` (a saved `auth.json` credential or URL), or `default`. Credentials are shown as `<redacted>` with their source. Configuration warnings (restricted values, unknown sections, and ignored keys) appear under `Ignored settings:`, and the trust decision is explained with a `trust:` line.
- `dx config path` prints the user configuration file path.
- `dx config validate` checks the effective configuration. Invalid syntax or values exit 1 with the file named; warnings and restricted settings are reported and the command still exits 0.
- `dx config init` creates the user configuration with an owner-only template and refuses to overwrite an existing file.
- `dx config edit` opens the user configuration (creating it if missing) in `$VISUAL`, then `$EDITOR`; it fails without creating the file when neither is set, and an editor failure or non-zero exit fails the command.
- `dx config set <key> <value>` and `dx config unset <key>` edit scalar settings in the user configuration. They preserve comments, unrelated keys, and line endings, validate the value (including canonical model pins) before writing atomically, and refuse collection or map settings. Edit settings inside inline tables by hand. `provider.model` is the onboarding-supported pin; for example:

```sh
dx config set provider.model openrouter:anthropic/claude-sonnet-4
dx config unset provider.model
```

## `[telegram]`

`allowed_user_ids` is an array of positive integer Telegram user IDs (default `[]`). Only the user file and explicit `--config` may set it. A higher layer replaces the list, as does repeated `--allow-user` on [`dx telegram`](telegram.md). An empty list prevents startup. Even trusted project and system files cannot grant access. Set `DX_TELEGRAM_BOT_TOKEN` in the launch environment only; never put the token in TOML.

## `[provider]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `model` | string | unset | Canonical pin `route:model-id`; routes are `openrouter`, `opencode-go`, `chatgpt`, `litellm`. No built-in model. |
| `litellm_base_url` | string | `http://localhost:4000/v1` | Absolute `http(s)` URL with optional path, or `host:port` shorthand. No credentials, query, or fragment. Normalized to end in `/v1`. |
| `catalog_timeout_ms` | integer | `10000` | `>= 1`; deadline for catalog requests. |

## `[network]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `proxy` | string | `"env"` | `"env"`, `"direct"`, or a credential-free URL with scheme `http`, `https`, `socks4`, `socks4a`, `socks5`, or `socks5h`. No path except optional `/`, query, fragment, or whitespace. Applies to providers, ChatGPT sign-in, and remote MCP — not shell commands. |

## `[agent]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `max_steps` | integer | unset (unlimited) | `>= 1`; per-turn model step cap. |
| `max_output_tokens` | integer | computed | `>= 1`; bounded by model context/output metadata. Sent on Chat Completions routes, applied locally on ChatGPT subscriptions. |
| `context_limit` | integer | unset | `>= 1`; overrides catalog context window. |
| `context_limit_fallback` | integer | `16384` | `>= 1`; used only when catalog has no usable limit. |
| `mode` | string | `"coding"` | `"coding"` or `"plan"`. Plan blocks mutations and sandboxes shell/codemode commands. |
| `reasoning_effort` | string | `"default"` | `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`; `default` sends no reasoning field. |
| `system_prompt_extra` | string | unset | Appended to the built-in system prompt. |
| `models` | map | empty | Per-model reasoning overrides; see below. |
| `compaction` | table | empty | Automatic context compaction; see below. |

### `[agent.models]`

```toml
[agent.models."deepseek/deepseek-v4.1-flash"]
thinking_level_map = { high = "high", max = "unsupported" }
```

Keys match the exact model id, or else the first key whose tail after the last `/` matches. `thinking_level_map` maps reasoning levels (`default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) to a provider value; `"unsupported"` hides that level. Non-empty higher maps replace lower maps.

### `[agent.compaction]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `keep_recent_tokens` | nonnegative integer | 20000 | Optional recent suffix for automatic compaction and unfinished manual work. Clamped to the available window after the reply reserve. Zero still protects live input and unresolved tools. |
| `background` | boolean | false | Prepare a checkpoint after a settled turn at 90% of the automatic trigger. Unused requests may still be billed. |
| `threshold_percent` | integer | unset | `1..=100`; start automatic compaction earlier. Only moves compaction earlier than the built-in reserve trigger; `100` opts out of an earlier global trigger, not compaction itself. |
| `models` | map<string, integer> | empty | Keys must be canonical pins; values `1..=100`. Exact pin wins over the global threshold; same model id on another route does not match. Entries merge across layers. |

Automatic compaction reserves room for the reply. Summarizing can cost multiple model requests. `/compact [instructions]` manually compacts the root conversation or the viewed member immediately, ignoring the trigger. See [Behavior](design.md#d11--sessions-context-and-usage).

## `[shell]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `default_timeout_ms` | integer | `120000` | `0` disables the timeout. |
| `max_output_bytes` | integer | `262144` | `>= 1`; capture limit. |
| `deny_env` | string array | `[]` | Environment variable names removed from every shell. Provider credential keys and configured MCP credential names are always denied too. |
| `notify_on_exit` | bool | `true` | Wake an idle agent when a background process exits. |

## `[ui]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `max_image_encoded_bytes` | integer | `20971520` | `>= 1`; attachment limit. |
| `mouse` | bool | `true` | Terminal mouse capture and wheel scrolling. |
| `show_reasoning` | bool | `false` | Show display-only provider reasoning in the transcript. |
| `notifications` | bool | `true` | Bell/desktop notifications for attention events. |
| `notify_command` | string array | unset | Command replacing `notify-send dx <message>`. Empty uses `notify-send`. Authority-bearing. |

## `[skills]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `active` | string array | `[]` | Skill names to include in every system prompt, in order. Only user config, `--config`, or a trusted project may set this. |
| `paths` | string array | `[]` | Extra skill roots. Relative paths resolve from the project root; absolute paths stay absolute. Non-empty higher lists replace lower ones. Only user config, `--config`, or a trusted project may contribute. |

```toml
[skills]
active = ["ponytail", "using-superpowers"]
```

Only activate installed skills whose instructions you want in every request. Untrusted project roots are skipped for automatic loading, even when they contain a matching name.

Each skill is a directory with `SKILL.md`. See [Skills](design.md#d12--skills) for discovery order and `/skill:<name>` behavior.

## `[agents]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `enabled` | bool | `true` | Allow child agents. |
| `max_depth` | integer | ignored | Accepted for compatibility; warns and is ignored because children are single-level. |
| `max_concurrent` | integer | `4` | `>= 1`; running children per session. |
| `max_spawns_per_turn` | integer | `16` | `>= 1`; children one root turn may start. |
| `worktree_root` | path | state dir | Base for isolated worktrees; outside the project so builds do not walk them. |
| `shared_target_dir` | path | unset | Exported as `CARGO_TARGET_DIR` to children. |
| `wake_on_finish` | bool | `true` | Wake an idle parent to deliver a finished child's notice. |
| `roles` | map | empty | Roles override built-ins; see below. |

### `[agents.roles.<name>]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `instructions` | string | `""` | Prepended to the child's system prompt. |
| `tools` | string array | inherit | Plain names replace inherited tools; `[]` means none; signed entries edit the inherited set: `+name` adds, `-name` removes. Mixing plain and signed entries, blank names, bare signs, or `+x` with `-x` is an error. Children can never gain tools the parent lacks; agent/control tools are always excluded. |
| `isolation` | string | `"shared"` | `shared`/`none`, `worktree`/`isolated`, or `integration` (swarm only). Unknown values warn and fall back to shared. |

Built-in roles: `general`, `researcher`, `reviewer`, `architect`, `verifier`, `implementer`. A configured role with the same name replaces the built-in.

## `[tools]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `disabled` | string array | `[]` | Withhold tools from the model and inherited child tools. Known names include built-ins and conditional tools; `mcp__server__tool` names are resolved after MCP startup. Unknown non-MCP names fail startup. Restricted layers only add denials. |
| `lazy_mcp` | bool | `true` | Defer MCP schemas until `tool_search`. Only user config and `--config` may set it. |
| `codemode_timeout_ms` | integer | `300000` | `1000..=3600000`; wall limit for one codemode script including nested calls. |

Known names: `read_file`, `write_file`, `edit_file`, `ask_user_question`, `present_plan`, `skill`, `tool_search`, `codemode`, `bash`, `process_output`, `process_status`, `process_list`, `process_wait`, `process_stop`, `recall`, `task_create`, `task_update`, `task_list`, `spawn_agents`, `agent_wait`, `agent_status`, `agent_steer`, `agent_remove`, `agent_update`, `board_post`, `board_read`, `swarm_land`.

Releases before `apply_patch` was removed may have it in `disabled`. Remove only `apply_patch` from those lists and keep every other denial; unknown non-MCP names still fail validation.

## `[swarm]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `budget_usd` | decimal string | `"5"` | Positive decimal covering coordinator and member requests. Exhaustion pauses working members. Untrusted layers may lower it, not raise it. |

## `[warming]`

Opt-in billable keep-alive requests while the interactive session is idle. Disabled by default.

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | Enable idle warming. |
| `interval` | duration string | `"4m"` | Time between warming requests; positive. Units: `s`/`sec`/`seconds`, `m`/`min`/`minutes`, `h`/`hr`/`hours`; values may concatenate. |
| `duration` | duration string | `"30m"` | Active window after the latest normal request; greater than `interval`, at most 24 hours. |
| `prompt` | string | `"Do not perform any work or call any tools. Reply with: OK"` | Transient prompt; empty keeps the default. |

Invalid timing disables warming with a warning instead of failing startup. Warming responses use no tools and add no history; input interrupts warming and a cache miss stops it for the session.

## `[mcp]`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `startup_timeout_ms` | integer | `12000` | `>= 1`; per-server deadline for starting and listing tools (servers start concurrently). |
| `servers` | map | empty | `[mcp.servers.<name>]` definitions; only user config, `--config`, or a trusted project may set them. |

### `[mcp.servers.<name>]`

Choose exactly one transport:

| Key | Type | Applies to | Notes |
| --- | --- | --- | --- |
| `command` | string array | local | Non-empty program and arguments. Mutually exclusive with `url`. |
| `url` | string | remote | Streamable HTTP endpoint. Mutually exclusive with `command`. |
| `cwd` | string | local | Relative to project root unless absolute. |
| `pass_env` | string array | local | Environment variable *names* passed to the server. `PATH`, `HOME`, `TMPDIR` are available by default; a listed unset variable is an error. |
| `bearer_token_env` | string | remote | Name of the environment variable holding the bearer token. |
| `headers` | map<string, string> | remote | Header name to environment variable *name*. |
| `plan` | string | both | `"mutating"` (default) denies this server's tools in plan mode; `"read-only"` allows them. Only mark a server read-only when it actually is. |

Credential variable names may not use provider credential variables (`OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `LITELLM_API_KEY`, `OPENAI_API_KEY`, `DX_CHATGPT_ACCOUNT_ID`, `DX_CHATGPT_*_TOKEN`, `DX_TELEGRAM_BOT_TOKEN`). Variables named in server config are automatically added to shell denials. Local plan-mode servers receive no `pass_env`; remote read-only depends on the server itself.

## Example

```toml
[provider]
model = "openrouter:anthropic/claude-sonnet-4"

[agent]
mode = "coding"
reasoning_effort = "high"

[agent.compaction]
threshold_percent = 80

[agent.compaction.models]
"opencode-go:deepseek-v4.1-flash" = 70

[network]
proxy = "http://proxy.example.net:3128"

[tools]
disabled = ["recall"]

[agents.roles.reader]
instructions = "Read the requested files and summarize them."
tools = ["read_file", "recall"]

[mcp.servers.linear]
url = "https://mcp.linear.app/mcp"
bearer_token_env = "LINEAR_TOKEN"
```
