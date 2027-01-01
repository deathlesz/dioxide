# Nix

[Usage](../README.md) · [Configuration](configuration.md) · [Developing](../AGENTS.md)

## Flake outputs

- `packages.<system>.dx` / `default`: wrapped `dx` plus the static `dx-codemode-worker`; runtime tools (`bash`, `git`, `coreutils`, `bwrap`, `libnotify`) are appended to `PATH` as fallbacks.
- `overlays.default`: builds `dx` against the consumer's nixpkgs with the same package recipe.
- `nixosModules.dx` / `default`: installs the system package and writes `/etc/xdg/dx/config.toml` plus `/etc/xdg/dx/skills/*`.
- `homeModules.dx` / `default`: installs the user package and writes `$XDG_CONFIG_HOME/dx/config.toml` plus `$XDG_CONFIG_HOME/dx/skills/*`.
- `devShells.default`: Rust toolchain, rust-analyzer, cargo-nextest, cargo-deny, cargo-audit, nixfmt/treefmt, Git, Python, Bubblewrap, libnotify, `RUST_SRC_PATH`.
- `formatter`: `nixfmt-tree` (`nix fmt` formats every `.nix` file).
- `checks`: package build, Cargo fmt/Clippy/tests, cargo-deny, RustSec audit, Nix module evaluation, and `nixfmt --check`. See [Checks](#checks).

## Packaging

`nix/package.nix` uses Crane:

- Rust sources are an explicit allow-list: root manifests, crate manifests/Rust sources, `dx-codemode-worker/src/bridge.js`, and each crate's `tests/fixtures` and `tests/support` directories. Add new embedded test data there or extend the allow-list; do not rely on the whole tree.
- Third-party crates are vendored from `Cargo.lock`. `dx` uses GNU targets; the companion `dx-codemode-worker` and its `sandbox_probe` example are built separately as a static musl output. The probe is a separate output used by tests, not shipped in the package.
- `dx` is wrapped to append runtime tools to `PATH`, so user-installed tools still win. It does not pin provider defaults or credentials.
- The package build skips tests (`doCheck = false`); checks run the suite so source edits rebuild quickly.

Version consistency: `Cargo.toml` `rust-version`, `RUST_TOOLCHAIN` in `.github/workflows/release.yml`, and the Dockerfile builder image move together. GitHub Actions are pinned by SHA; Docker base images by tag and digest.

When Nix files, `Cargo.lock`, or `deny.toml` change, run:

```bash
nix fmt
nix flake check
```

Use `nix build --no-link` to avoid a `result` symlink. Use `git add -N <file>` for new flake inputs. Never use `path:.` because it copies `.env` into the public Nix store.

## Modules

The default package includes [Telegram](telegram.md). Use `settings.telegram.allowed_user_ids = [ 123456789 ];` in user configuration. System configuration cannot grant access. Supply `DX_TELEGRAM_BOT_TOKEN` at launch, never in the Nix store.

### Usage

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

Both install dx from dx's nixpkgs pin. To use yours:

```nix
{
  nixpkgs.overlays = [dx.overlays.default];
  programs.dx.package = pkgs.dx;
}
```

**Never put credentials in the Nix store**, including via `home.sessionVariables`. Use `dx login <route>` or export API keys at runtime. Nix cannot grant project trust.

### Options

Under `programs.dx`: `enable` (default false), `package` (default `dx.packages.<system>.dx`), `settings` and `skills` (default `{}`).

#### `programs.dx.settings`

The Nix options are a typed subset of the TOML schema and are rendered to `dx`'s config file with unset values omitted, so lower-priority layers keep their values. For types, ranges, defaults, and behavior, see [Configuration](configuration.md). TOML-only keys not exposed by the modules: `agent.models`, `shell.notify_on_exit`, `ui.notifications`, and `ui.notify_command`.

Use Home Manager for model selection and coding mode. NixOS does not offer `provider.model` and accepts only `agent.mode = "plan"`; it sets a lower-priority default that user config, `--config`, the environment, or CLI can override. NixOS can tighten limits. Home Manager only: `network.proxy`, `skills.paths`, `skills.active`, compaction, warming, MCP servers, `tools.lazy_mcp`, and `tools.codemode_timeout_ms`. `provider.litellm_base_url` is accepted in both scopes. Integers are positive unless noted.

| Setting | Type | Meaning |
| --- | --- | --- |
| `provider.model` | string | Billing pin `route:model-id`; user scope only. |
| `provider.litellm_base_url` | string | LiteLLM gateway base URL. `LITELLM_BASE_URL` and a URL saved by `dx login litellm` take precedence. |
| `provider.catalog_timeout_ms` | int | Catalog deadline. |
| `network.proxy` | string | `env` (default), `direct`, or a credential-free proxy URL. |
| `agent.max_steps` | int | 1–100,000 per turn; unlimited if unset. |
| `agent.max_output_tokens` | int | 1–4,294,967,295 tokens. |
| `agent.context_limit`, `agent.context_limit_fallback` | int | Override catalog window or fill missing data. |
| `agent.reasoning_effort` | string | `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `agent.mode` | string | `coding` or `plan`; system scope accepts only `plan`. |
| `agent.system_prompt_extra` | lines | Appended instructions. |
| `agent.compaction.threshold_percent` | int | Earlier trigger (1–100); never delays automatic compaction. |
| `agent.compaction.models` | attrs of int | Exact `route:model-id` overrides (1–100). `100` skips the earlier trigger. |
| `shell.default_timeout_ms` | int | 0 disables the timeout. |
| `shell.max_output_bytes` | int | Capture limit. |
| `shell.deny_env` | strings | Variables removed from shells. |
| `ui.max_image_encoded_bytes` | int | Attachment limit. |
| `ui.mouse`, `ui.show_reasoning` | bool | Mouse capture and reasoning display. |
| `skills.active` | strings | Ordered skill names to keep in the system prompt. |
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
| `agents.roles.<name>.isolation` | string | `shared`, `worktree`, or swarm `integration`. |
| `swarm.budget_usd` | string | Positive decimal, default `"5"`. |
| `warming.enabled` | bool | Billable idle requests (default false). |
| `warming.interval`, `warming.duration` | string | Default `"4m"` apart for `"30m"` after a normal request; 24h maximum duration. |
| `warming.prompt` | string | Transient keep-alive prompt. |
| `mcp.startup_timeout_ms` | int | Only `[mcp]` option offered in the system scope. |

### Subagent roles

Roles replace built-ins but cannot exceed parent permissions. For a reader, allow specific tools:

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

Names allow letters, digits, `.`, `_`, and `-`, but must not start with `.`. Modules link each skill separately under `dx/skills` beside the config, leaving user-installed skills writable. dx will not overwrite managed links.

## Checks

`nix flake check` evaluates and runs:

- `dx` package build and static codemode worker/probe build.
- `dx-tests`: hermetic workspace suite with nextest (`--no-fail-fast`, fast profile) and sandbox test binaries.
- `dx-clippy`, `dx-fmt`, `dx-deny`, `dx-audit` (RustSec database pinned in `flake.lock`; run `nix flake update advisory-db` to refresh), `nix-format`.
- `dx-modules`: evaluates both modules without activation, including rendered TOML, skill links, disabled-module behavior, invalid skill name assertions, writable skills, and scope restrictions.
