# NixOS and Home Manager modules

## Usage

Add `inputs.dx.url = "github:deathlesz/dioxide";` to your flake. Import either or both:

- `dx.nixosModules.dx` for `/etc/xdg/dx/config.toml`
- `dx.homeModules.dx` for `$XDG_CONFIG_HOME/dx/config.toml`

Home Manager example:

```nix
programs.dx = {
  enable = true;
  settings.provider.model = "openrouter:anthropic/claude-sonnet-4";
};
```

Both install dx from its own nixpkgs pin. To use yours:

```nix
{
  nixpkgs.overlays = [dx.overlays.default];
  programs.dx.package = pkgs.dx;
}
```

**Never put credentials in the Nix store**, including via `home.sessionVariables`. Use `dx login <route>` or export API keys at runtime. Nix cannot grant [project trust](design.md#d02--project-root-and-configuration).

## Options

Under `programs.dx`, `enable` defaults to false, `package` to `dx.packages.<system>.dx`, and `settings` and `skills` to `{}`.

### `programs.dx.settings`

Use Home Manager for model selection and to switch to coding mode. NixOS does not offer `provider.model`, and accepts only `agent.mode = "plan"`, which sets a lower-priority default that user config, `--config`, the environment or CLI can override. NixOS can tighten limits.

Home Manager only: `network.proxy`, `skills.paths`, compaction, warming, MCP servers, `tools.lazy_mcp` and `tools.codemode_timeout_ms`. `provider.litellm_base_url` is accepted in both scopes. Integers are positive unless noted.

| Setting | Type | Meaning |
| --- | --- | --- |
| `provider.model` | string | Billing pin: `route:model-id`. User scope only. |
| `provider.litellm_base_url` | string | LiteLLM gateway base URL; default `http://localhost:4000/v1`. `LITELLM_BASE_URL` and a URL saved by `dx login litellm` take precedence. |
| `provider.catalog_timeout_ms` | int | Catalog deadline. |
| `network.proxy` | string | `env` (default), `direct` or a [proxy URL](design.md#d02--project-root-and-configuration). |
| `agent.max_steps` | int | 1–100,000 per turn; unlimited if unset. |
| `agent.max_output_tokens` | int | 1–4,294,967,295 tokens. |
| `agent.context_limit`, `agent.context_limit_fallback` | int | Override catalog window or fill missing data, respectively. |
| `agent.reasoning_effort` | string | `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `agent.mode` | string | `coding` or `plan`; system scope accepts only `plan`. |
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

Roles replace built-ins but can't exceed parent permissions. For a reader, allow specific tools:

```nix
programs.dx.settings.agents.roles.reader = {
  instructions = "Read the requested files and summarize them.";
  tools = ["read_file"];
};
```

See [worktree limits](design.md#d14--worktrees).

## MCP servers

Under `programs.dx.settings.mcp.servers.<name>`, choose one transport:

- Local: `command` (argument list), optional `cwd` relative to the project root and `pass_env` (variable names).
- Remote: `url`, optional `bearer_token_env` (variable name) and `headers` (header names mapped to variable names).

Only `plan = "read-only"` allows planning. Local planning servers get no network or `pass_env`; install executables ahead of time. Remote servers must enforce read-only behavior themselves.

```nix
programs.dx.settings.mcp.servers = {
  filesystem = {
    command = ["mcp-server-filesystem" "/work"];
    pass_env = ["HOME"];
    plan = "read-only";
  };
  linear = {
    url = "https://mcp.linear.app/mcp";
    bearer_token_env = "LINEAR_TOKEN";
  };
};
```

Install `mcp-server-filesystem` on `PATH` and export `LINEAR_TOKEN` before launching dx.

## Pinned skills

```nix
programs.dx.skills.commit = ./skills/commit; # contains SKILL.md
```

Names allow letters, digits, `.`, `_` and `-`, but must not start with `.`. Modules link each skill under `dx/skills` beside the config. dx won't overwrite managed links.

## Checks

`nix flake check` evaluates both modules without activation (`dx-modules`).
