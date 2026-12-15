# NixOS and Home Manager modules

## Usage

Add `inputs.dx.url = "github:deathlesz/dioxide";` to your flake. Import `dx.nixosModules.dx` for system defaults or `dx.homeModules.dx` for user overrides. You can use both.

```nix
programs.dx = {
  enable = true;
  settings.provider.model = "openrouter:anthropic/claude-sonnet-4";
};
```

NixOS writes `/etc/xdg/dx/config.toml`; Home Manager writes `$XDG_CONFIG_HOME/dx/config.toml`. Unset options leave lower layers intact. Both install dx from its own nixpkgs pin. To use yours:

```nix
{
  nixpkgs.overlays = [dx.overlays.default];
  programs.dx.package = pkgs.dx;
}
```

**Never put credentials in the Nix store**, including via `home.sessionVariables`. Use `dx login <route>` or export API keys at runtime. Nix cannot grant [project trust](design.md#d02--project-root-and-configuration).

## Options

Under `programs.dx`, set `enable` (default `false`), `package` (default `packages.<system>.dx`), `skills` (named paths) and `settings` (non-secret TOML options). Both sets default to `{}`.

### `programs.dx.settings`

Integers are positive unless noted. Use Home Manager for model and endpoint selection, coding mode, proxy, extra skill paths, compaction, warming and MCP servers. System config cannot grant these permissions or relax limits.

| Setting | Type | Meaning |
| --- | --- | --- |
| `provider.model` | string | Billing pin: `route:model-id`. |
| `provider.base_url` | string | OpenRouter only. |
| `provider.catalog_timeout_ms` | int | Catalog deadline. |
| `network.proxy` | string | `env` (default), `direct` or a [proxy URL](design.md#d02--project-root-and-configuration). |
| `agent.max_steps` | int | Per turn; unlimited if unset. |
| `agent.max_output_tokens` | int | Output budget. |
| `agent.context_limit`, `agent.context_limit_fallback` | int | Override catalog window or fill missing data, respectively. |
| `agent.reasoning_effort` | string | `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `agent.mode` | string | `coding` or `plan`. |
| `agent.system_prompt_extra` | lines | Appended instructions. |
| `agent.compaction.threshold_percent` | int | Earlier trigger (1–100); never delays automatic compaction. |
| `agent.compaction.models` | attrs of int | Exact `route:model-id` overrides (1–100). Use 100 to skip the earlier trigger. |
| `shell.default_timeout_ms` | int | 0 disables the timeout. |
| `shell.max_output_bytes` | int | Capture limit. |
| `shell.deny_env` | strings | Variables removed from shells. |
| `ui.max_image_encoded_bytes` | int | Attachment limit. |
| `ui.mouse`, `ui.show_reasoning` | bool | Mouse capture and reasoning display. |
| `skills.paths` | paths | Extra discovery roots. |
| `tools.disabled` | strings | Also withheld from children. |
| `tools.lazy_mcp` | bool | Defer schemas until `tool_search` (default true). |
| `tools.codemode_timeout_ms` | int | 1,000–3,600,000; default 300,000. |
| `agents.enabled` | bool | Allow children (default true). |
| `agents.max_concurrent`, `agents.max_spawns_per_turn` | int | Concurrent children and spawns per root turn. |
| `agents.worktree_root`, `agents.shared_target_dir` | string | Worktree base and child `CARGO_TARGET_DIR`. |
| `agents.wake_on_finish` | bool | Wake on member reports or addressed posts. |
| `agents.roles.<name>.instructions` | lines | Role instructions. |
| `agents.roles.<name>.tools` | strings | Omit to inherit, `[]` for none, names to replace, or `+name`/`-name` to adjust. |
| `agents.roles.<name>.isolation` | string | `shared`, `worktree` or swarm `integration`. |
| `swarm.budget_usd` | string | Positive decimal, default `"5"`. |
| `warming.enabled` | bool | Billable idle requests (default false). |
| `warming.interval`, `warming.duration` | string | Default `"4m"` apart for `"30m"` after a normal request; 24h maximum duration. |
| `warming.prompt` | string | Transient keep-alive prompt. |
| `mcp.startup_timeout_ms` | int | Only system-level MCP option. |

### Subagent roles

A named role replaces the built-in definition. Children cannot gain tools the parent lacks. Removing Bash alone does not prevent writes. See [worktree limits](design.md#d14--worktrees).

```nix
programs.dx.settings.agents.roles.reader = {
  instructions = "Only read.";
  tools = ["-bash"]; # edit the inherited set
  isolation = "shared";
};
```

## MCP servers

Under `programs.dx.settings.mcp.servers.<name>`, choose one transport:

- Local: `command` (argument list), optional `cwd` relative to the project root and `pass_env` (variable names).
- Remote: `url`, optional `bearer_token_env` (variable name) and `headers` (header names mapped to variable names).

Set `plan` to `"mutating"` or `"read-only"`. Only the latter allows planning. Local planning servers get no network or `pass_env`, so `npx` may fail. Remote read-only behavior depends on the server.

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

Export `LINEAR_TOKEN` before launching dx. A missing variable prevents that server from starting.

## Pinned skills

```nix
programs.dx.skills.commit = pkgs.fetchFromGitHub {
  owner = "example";
  repo = "dx-skill-commit";
  rev = "0123456789abcdef0123456789abcdef01234567";
  hash = "sha256-...";
};
```

Each name is one path segment using letters, digits, `.`, `_` or `-`. Modules link skills individually under `dx/skills` beside the config. Manually installed skills can coexist; dx refuses to overwrite managed links.

## Checks

`nix flake check` evaluates both modules without activation (`dx-modules`).
