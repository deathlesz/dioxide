# NixOS and Home Manager modules

Both modules live under `programs.dx`, install the `dx` package, generate a non-secret `config.toml`, and link pinned skills. Neither writes credentials.

| Flake output | Purpose |
| --- | --- |
| `packages.<system>.dx` (also `default`) | The `dx` binary (Linux only) |
| `overlays.default` | Adds `pkgs.dx`, built against your nixpkgs |
| `nixosModules.dx` | System layer, `/etc/xdg/dx` |
| `homeModules.dx` | User layer, `$XDG_CONFIG_HOME/dx` |
| `checks.<system>.dx-modules` | Evaluates both modules |

By default the modules install the package built against dx's own nixpkgs pin. To use yours:

```nix
{
  nixpkgs.overlays = [dx.overlays.default];
  programs.dx.package = pkgs.dx;
}
```

## Usage

```nix
# flake input: inputs.dx.url = "github:deathlesz/dioxide";
# NixOS: add dx.nixosModules.dx — Home Manager: add dx.homeModules.dx
programs.dx = {
  enable = true;
  settings.provider.model = "openrouter:anthropic/claude-sonnet-4";
};
```

- **NixOS** adds `dx` to `environment.systemPackages`, writes `/etc/xdg/dx/config.toml`, and links skills at `/etc/xdg/dx/skills/<name>`. dx reads the first existing system config directory in `XDG_CONFIG_DIRS` (default `/etc/xdg`).
- **Home Manager** adds `dx` to `home.packages`, writes `$XDG_CONFIG_HOME/dx/config.toml`, and links each skill individually, so skills added with `dx skills install` can sit beside declarative ones.

Use both: host defaults in NixOS, per-user overrides in Home Manager.

## Options

| Option | Type | Notes |
| --- | --- | --- |
| `programs.dx.enable` | bool (`false`) | Install the package and write config. |
| `programs.dx.package` | package | Defaults to `packages.<system>.dx`. |
| `programs.dx.skills` | attrs of path (`{}`) | Pinned skills, linked as `<skills-root>/<name>`. |
| `programs.dx.settings` | attrs (`{}`) | Non-secret settings. Unset options are omitted from the TOML, so they never override lower layers. |

### `programs.dx.settings`

Options mirror `config.toml`. Numeric limits start at `1`, except `shell.default_timeout_ms`, where `0` disables the timeout. Money is a decimal string (`swarm.budget_usd`), because dx keeps amounts exact.

| Setting | Type | Notes |
| --- | --- | --- |
| `provider.model` | string | Default `route:model-id` pin (`--model` and `DX_MODEL` override it). |
| `provider.base_url` | string | OpenRouter endpoint. **User layer only.** |
| `provider.catalog_timeout_ms` | int | Model catalog deadline. |
| `network.proxy` | string | Outbound HTTP proxy URL, `"env"`, or `"direct"`. **Home Manager only.** |
| `agent.max_steps` | int | Tool steps per turn; unlimited when unset. |
| `agent.max_output_tokens` | int | Output token budget. |
| `agent.context_limit` | int | Context window; overrides catalog metadata. |
| `agent.context_limit_fallback` | int | Window assumed when metadata is missing. |
| `agent.reasoning_effort` | enum | `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `agent.mode` | `"coding"` \| `"plan"` | `plan` denies writes and sandboxes shell commands. |
| `agent.system_prompt_extra` | lines | Appended to the system prompt. |
| `agent.compaction.threshold_percent` | int | Start automatic compaction once the estimate reaches this percentage (1–100) of the context window, when earlier than the built-in reserve trigger. `100` opts a model out of a global earlier trigger. **Home Manager only.** |
| `agent.compaction.models` | attrs of int | Per-model percentages (1–100) keyed by an exact canonical `route:model-id` pin, e.g. `"opencode-go:deepseek-v4.1-flash"`. An exact entry wins over `threshold_percent` and never matches the same id on another route. **Home Manager only.** |
| `shell.default_timeout_ms` | int | Default shell timeout. |
| `shell.max_output_bytes` | int | Captured output cap. |
| `shell.deny_env` | list of string | Env vars stripped from every tool shell. |
| `ui.max_image_encoded_bytes` | int | Image attachment size cap. |
| `ui.mouse` | bool | Mouse capture for scrolling and selection. |
| `ui.show_reasoning` | bool | Render provider reasoning. |
| `skills.paths` | list of path | Extra skill roots. **User layer only.** |
| `tools.disabled` | list of string | Tools withheld from the model and child agents. |
| `tools.lazy_mcp` | bool | Defer MCP schemas until `tool_search` (default `true`); set `false` for eager schemas. Home Manager/user config or `--config` only. |
| `tools.codemode_timeout_ms` | int | Wall budget for one codemode script, 1000–3600000 ms (default 300000). Home Manager/user config or `--config` may raise it; an untrusted project may only shorten it. |
| `agents.enabled` | bool | Allow child agents (default on). |
| `agents.max_concurrent` | int | Simultaneous children. |
| `agents.max_spawns_per_turn` | int | Children per root turn. |
| `agents.worktree_root` | string | Base directory for isolated worktrees. |
| `agents.shared_target_dir` | string | `CARGO_TARGET_DIR` exported to children. |
| `agents.wake_on_finish` | bool | Wake an idle agent when a member ends a turn or a board post addresses it. |
| `agents.roles.<name>.instructions` | lines | Extra role instructions. |
| `agents.roles.<name>.tools` | list of string | Omit to inherit, `[]` for none, a plain list to replace, or `"+name"`/`"-name"` entries to edit the inherited set. |
| `agents.roles.<name>.isolation` | `"shared"` \| `"worktree"` \| `"integration"` | `worktree` gives the child its own `HEAD` checkout; `integration` runs a swarm member inside the swarm's integration worktree. |
| `swarm.budget_usd` | string | Budget for one `/swarm` run in US dollars, e.g. `"5"` or `"12.50"`; `5` when unset. An untrusted project may lower it but not raise it. |
| `warming.enabled` | bool | Send periodic keep-alive requests while an interactive TUI session is idle, to keep provider prompt caches warm. Off by default. **User layer only.** |
| `warming.interval` | string | Idle time between warming requests, e.g. `"4m"`; defaults to four minutes. |
| `warming.duration` | string | Active warming window from the latest normal request, e.g. `"30m"`; defaults to 30 minutes, and may not exceed 24 hours. |
| `warming.prompt` | string | Transient keep-alive prompt appended to each warming request. |
| `mcp.startup_timeout_ms` | int | MCP startup deadline (the only MCP option in system scope). |
| `mcp.servers.<name>.command` | list of string | Local stdio command; exclusive with `url`. **User layer only.** |
| `mcp.servers.<name>.cwd` | string | Working directory (relative to the project root). |
| `mcp.servers.<name>.pass_env` | list of string | Env var *names* passed to a local server. |
| `mcp.servers.<name>.url` | string | Remote Streamable HTTP URL; exclusive with `command`. **User layer only.** |
| `mcp.servers.<name>.bearer_token_env` | string | Env var *name* holding a bearer token. |
| `mcp.servers.<name>.headers` | attrs of string | Header name to env var *name*. |
| `mcp.servers.<name>.plan` | `"read-only"` \| `"mutating"` | `read-only` allows the server in plan mode. |

dx ignores `network.proxy`, `provider.base_url`, `skills.paths`, `[mcp.servers.*]`, `[warming]`, and `[agent.compaction]` in system config, because they redirect credentials, widen sandbox reads, launch programs, spend money in the background, or spend it on extra summarize requests. The NixOS module therefore omits them; set them in Home Manager or in a `--config` file (`DX_BASE_URL` is also available for the provider endpoint).

### Outbound HTTP proxy

```nix
programs.dx.settings.network.proxy = "http://proxy.example.net:3128";
```

This produces `[network] proxy` in the user layer, below a trusted project and an explicit `--config` file. Unset means dx defaults to `"env"` (standard `HTTP_PROXY`/`HTTPS_PROXY` for the destination scheme, `ALL_PROXY` fallback, and `NO_PROXY` exclusions, including lowercase variants). An explicit HTTP(S) or SOCKS4/4a/5/5h URL sets one proxy for both destination schemes and keeps `NO_PROXY` matching. The URL scheme is the protocol to the proxy; `"direct"` disables all proxying. TLS uses bundled Mozilla roots, not host enterprise CAs. Use supported runtime proxy environment variables for authentication in `"env"` mode: never put credentials in the Nix store.

This setting covers provider requests/catalogs, ChatGPT token exchange/refresh/JWKS, and native remote HTTP MCP in both modes except credentialed plaintext literal loopback, which always goes direct. It does not affect subprocesses, the sign-in browser, or the incoming callback. See [design.md](design.md#d02--project-root-and-configuration) for validation and trust rules.

### Subagent roles

Built-in roles (`general`, `researcher`, `reviewer`, `architect`, `verifier`, `implementer`) need no configuration. A role configured under a built-in name replaces it entirely. A role's `tools` is resolved against the parent's tools, so a child never gains one the parent lacks, and `spawn_agents`, `agent_steer`, `agent_remove`, `agent_update`, `agent_wait`, `agent_status`, `ask_user_question`, and `present_plan` are always excluded. A role with `bash` is not read-only. Details: [design.md](design.md) D13.

```nix
programs.dx.settings.agents.roles.reader = {
  instructions = "Only read.";
  tools = ["-bash"]; # edit the inherited set
  isolation = "shared";
};
```

Write-capable roles should use `isolation = "worktree"`. A dirty working tree refuses that spawn, and dx never merges or commits child work. Inside a swarm the worktree is cut from the swarm's own integration branch and the member lands on it with `swarm_land`; `isolation = "integration"` instead runs the member inside that worktree, which is where a verifier reviews the assembled branch.

## Credentials

The Nix store is world-readable: never put keys or tokens in `programs.dx.settings`, `home.sessionVariables`, or any Nix-managed file. Provide `OPENROUTER_API_KEY` or `OPENCODE_GO_API_KEY` at runtime, or save one with `dx login <route>` or `/login <route>`. For ChatGPT, run `dx login chatgpt` and set `provider.model = "chatgpt:<id>";`. All saved credentials go to local XDG state, outside Nix.

## Project trust

Trusting a project's `.dx/config.toml` is an interactive runtime decision stored in `$XDG_STATE_HOME/dx/trust.json`. Nix cannot configure it. Manage decisions with `dx trust list` and `dx trust revoke`.

## MCP servers

```nix
programs.dx.settings.mcp.servers = {
  filesystem = {
    command = ["npx" "-y" "@modelcontextprotocol/server-filesystem" "/work"];
    pass_env = ["HOME"];
    plan = "read-only";
  };
  linear = {
    url = "https://mcp.linear.app/mcp";
    bearer_token_env = "LINEAR_TOKEN";
  };
};
```

Export `LINEAR_TOKEN` in the shell that launches dx; a missing variable fails that server with an error naming it. Tools appear as `mcp__<server>__<tool>`. In plan mode a server runs only with `plan = "read-only"`, and a local one then runs inside the sandbox (no network, no writable paths), so launchers like `npx` usually fail there. Use a remote `url` for servers you need while planning.

## Pinned skills

```nix
programs.dx.skills.commit = pkgs.fetchFromGitHub {
  owner = "example";
  repo = "dx-skill-commit";
  rev = "0123456789abcdef0123456789abcdef01234567";
  hash = "sha256-...";
};
```

Names are one path segment of letters, digits, `.`, `_`, or `-`; anything else fails an assertion. Skill directories are trusted read roots in plan mode. `dx skills install` and `update` refuse to overwrite Nix-managed links.

## Checks

`nix flake check` builds the package, runs the test suite (`dx-tests`), and evaluates both modules (`dx-modules`) without activation or network: enabling installs `dx`, only configured settings reach the TOML, the system module never exposes `network.proxy`, `provider.base_url`, `skills.paths`, `warming`, or `agent.compaction`, skills link individually, and invalid skill names fail.
