# dioxide (dx)

Breathe out code. A blazingly fast :fire:, Linux-first coding agent for the terminal.

> [!CAUTION]
> This is a personal project not intended for use anywhere outside my own machines. DO NOT USE THIS UNLESS YOU WANT YOUR PC BLOWN UP TO SMITHEREENS!
> Also it is a fully vibe-coded project, not a single line of code (or documentation for that matter) was written by me or any other human being (except this notice)!
> I have warned you.

## Install

Requires Linux. Plan mode and codemode need `bwrap` with user namespaces enabled (the Nix package includes `bwrap`; elsewhere install `bubblewrap`). Prebuilt binaries support `x86_64` and `aarch64` and need glibc 2.35+. Set up a model and credential for your route before the first prompt.

```bash
# Prebuilt dx and companion worker (x86_64 / aarch64)
# Optional: DX_VERSION (default: latest), DX_INSTALL_DIR (default: ~/.local/bin)
curl -fsSL https://github.com/deathlesz/dioxide/releases/latest/download/install.sh | sh

# Nix
nix run github:deathlesz/dioxide
nix profile install github:deathlesz/dioxide

# Cargo (Rust 1.90+; no codemode worker)
cargo install --git https://github.com/deathlesz/dioxide dx

# Docker (project mounted at /work; default namespace limits may block plan mode and codemode)
docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
```

See the [Installation guide](docs/installation.md) for platform limits, Docker/Bubblewrap notes, building the static worker beside `dx`, release verification, and the full build-from-source commands.

## Sign in

Set an environment key for an API-key route, or sign in:

```bash
export LITELLM_API_KEY=...          # or OPENROUTER_API_KEY / OPENCODE_GO_API_KEY
dx login chatgpt                    # browser sign-in (eligible ChatGPT plan)
dx login openrouter                 # masked API-key entry; opencode-go / litellm too
dx login litellm --url https://gateway.example.com   # LiteLLM gateway URL + key
dx logout litellm                   # forget saved key and URL (any route works)
```

Environment keys always win over saved ones. Saved credentials live owner-only in `$XDG_STATE_HOME/dx/auth.json`. The selected model's route prefix (`openrouter`, `opencode-go`, `chatgpt`, or `litellm`) chooses the account billed; missing credentials never fall back to another route. See [Authentication](docs/authentication.md) for SSH/ChatGPT, masked key entry, and revoking access.

## First prompt

```bash
# Full-screen TUI. An unconfigured first launch opens guided onboarding:
# choose ChatGPT, OpenRouter, OpenCode Go, or LiteLLM (or skip),
# discover models, pick a default, then type your prompt.
dx
```

Onboarding is stored in `$XDG_STATE_HOME/dx/onboarding.json`; configured installs, resumed sessions, and scripts skip it. `Esc` or the skip row dismisses it; reopen it later with `/onboarding` in the TUI (if already signed in, a Continue with current sign-in row goes straight to model discovery). If you skip, choose a model and sign in with `/model` and `/login`, or configure a model first.

Headless runs have no onboarding and no built-in default model. Provide an explicit or configured model and its route credential:

```bash
export OPENROUTER_API_KEY=...
dx run --model openrouter:anthropic/claude-sonnet-4 "fix the failing test"
dx run --model openrouter:anthropic/claude-sonnet-4 --format json "review the diff" > events.jsonl
dx run --model openrouter:anthropic/claude-sonnet-4 - < prompt.md
```

Model selection precedence: `--model`, then `DX_MODEL`, then `provider.model`. A headless resume/continue may use the session's saved model; headless runs never read the TUI's remembered `last_model.json`. Missing models or selected-route credentials fail before a turn starts or a new session is created, with exit code 2 and one concise `dx: ...` stderr line. Mid-turn failures report once on stdout (one `error:` line or one JSONL `error` event), keep stderr empty, and exit 1.

Editors can use dx through the Agent Client Protocol: configure your editor's ACP agent to run `dx acp` over stdio. See [ACP](docs/acp.md) for Zed/Neovim setup, protocol support, and trust/MCP notes.

## Telegram

Run `dx telegram --allow-user 123456789` in your project with `DX_TELEGRAM_BOT_TOKEN` set. Only allow people you trust with your OS account: **every allowed user can enable unsandboxed coding**. See [Telegram setup and commands](docs/telegram.md).

## Configure, trust, and autonomous coding

Settings are TOML, merged highest-first: CLI flags, environment (`DX_MODEL`, `DX_MODE`, …), `--config <file>`, `<project>/.dx/config.toml`, `$XDG_CONFIG_HOME/dx/config.toml`, `/etc/xdg/dx/config.toml`, defaults.

```toml
[provider]
model = "openrouter:anthropic/claude-sonnet-4"  # choose a pin from dx models

[tools]
disabled = ["recall"]
```

`dx config show` prints every effective setting with its source (`CLI`, `environment`, `explicit file`, `trusted project`, `project (untrusted)`, `user`, `system`, `stored`, `default`), redacts credentials, and explains the trust decision and ignored settings. `dx config validate`, `path`, `init`, `edit`, `set`, and `unset` work offline. See [Configuration](docs/configuration.md) and [Commands](docs/commands.md).

**Trust this project's configuration for this invocation only. Use only with projects you trust. The decision is not saved.** (`--trust-project`.) Project configuration is restricted by default. Trust gates authority-bearing settings: `provider.model`, `network.proxy`, `provider.litellm_base_url`, `ui.notify_command`, `skills.paths`, `mcp.servers`, `agent.compaction`, `warming` settings other than `enabled = false` alone, `agent.mode = "coding"`, `agent.max_output_tokens` (any explicit project value), and raising `agent.reasoning_effort`, `shell.max_output_bytes`, `tools.codemode_timeout_ms`, `agents.max_concurrent`, `agents.max_spawns_per_turn`, or `swarm.budget_usd` above lower/default values, plus re-enabling `agents.enabled` or `agents.wake_on_finish` after a lower layer disabled them. Untrusted project config may still set ordinary project settings: `agent.system_prompt_extra`, `agents.roles`, `agent.models`, `agents.worktree_root`, `agents.shared_target_dir`, `agent.max_steps`, `agent.context_limit`, `agent.context_limit_fallback`, `provider.catalog_timeout_ms`, `shell.default_timeout_ms`, `mcp.startup_timeout_ms`, UI preferences, `shell.notify_on_exit`, plan mode, tool denials, additional `shell.deny_env` entries, turning off warming/agents/wake-ups, and lower limits; system config has the same restrictions except it may set `provider.litellm_base_url` as a lower-priority default. `tools.lazy_mcp` is accepted only from user config or `--config`. See [Configuration trust rules](docs/configuration.md#trust-and-restricted-layers) for the complete list. Trust is recorded per canonical project root and exact config bytes in owner-only `trust.json`; editing the config invalidates it. Inspect with `dx config show`/`dx doctor`, list with `dx trust list`, and revoke with `dx trust revoke [path]` (takes effect next run).

**Coding mode runs commands without a sandbox or approval.** Model-requested commands can write outside the project, read any readable file (including credentials and session data), and use the network. Plan mode blocks local edits and sandboxes shell/codemode commands, but reads are not limited to the project and the provider still receives what dx sends it. See [Sandboxing](docs/sandboxing.md) and [Authentication](docs/authentication.md) for sandbox limits and credential removal.

## Guides and reference

- [Installation](docs/installation.md) — prerequisites, platform limits, build from source, verifying a release
- [Authentication](docs/authentication.md) — routes, `dx login`/`logout`, credentials, and revocation
- [Configuration](docs/configuration.md) — complete TOML schema, precedence, trust restrictions, env vars
- [Commands](docs/commands.md) — CLI and slash commands, scoped help/completions, verbose version, headless output/exit codes
- [Keybindings](docs/keybindings.md) — composer, interruption, rewind, pickers, drawers, and onboarding keys
- [Sessions](docs/sessions.md) — resume/continue, `dx sessions show/export/delete/prune`, sensitive exports, rewind
- [ACP](docs/acp.md) — `dx acp` editor frontend, protocol v1/v2, editor setup, trust/MCP notes, troubleshooting
- [Sandboxing](docs/sandboxing.md) — autonomous coding, plan mode, Bubblewrap limits, codemode isolation
- [Troubleshooting](docs/troubleshooting.md) — `dx doctor`, actual diagnostics, common errors, sessions, terminal, MCP
- [Features and reference](docs/features.md) — skills, MCP, codemode, compaction, subagents, swarms, HTTP proxy
- [Behavior](docs/design.md), [Architecture](docs/architecture.md), [Guidelines](docs/guidelines.md), [Nix](docs/nix.md)

Useful everyday commands:

```bash
dx models                             # catalog with copyable pins, e.g. openrouter:<id>
dx run --model openrouter:anthropic/claude-sonnet-4 "fix the failing test"
dx --continue                         # resume the newest saved session for this project
dx sessions                           # list saved sessions
dx sessions show <id>                 # Markdown transcript (warns on stderr: sensitive content)
dx sessions export <id> --format json # schema_version 1; explicit --format wins over --json
dx sessions delete <id> [--yes]       # confirms on a terminal; refuses active sessions
dx sessions prune --older-than 30 [--yes]
dx usage
dx doctor --json
dx completions bash                   # also zsh and fish
dx --version --verbose                # revision, architecture, worker, sandbox
```

Session exports contain the full transcript (prompts, replies, reasoning, tool arguments/output, file contents, attachment paths, and continuation state); treat them as sensitive. TUI exit prints `To resume this session: dx --resume <id>` for resumable sessions; headless runs stay script-clean.

## Development

See [guidelines](docs/guidelines.md), [architecture](docs/architecture.md), [behavior](docs/design.md), and [AGENTS.md](AGENTS.md) for the docs and repo-skills index. The optional pre-commit hook checks whitespace and, for Rust or Cargo changes, formatting and Clippy. Enable it with `git config --local core.hooksPath .githooks` unless you already use custom hooks.

For a local build, install Rustup and your distro's musl tools (`musl-gcc`), then set up the musl environment (also in [Installation](docs/installation.md)):

```bash
arch=$(uname -m)  # x86_64 or aarch64
gnu="$arch-unknown-linux-gnu"
musl="$arch-unknown-linux-musl"

rustup target add "$gnu" "$musl"

cc_key=$(printf '%s' "$musl" | tr '-' '_')
cargo_key=$(printf '%s' "$musl" | tr '[:lower:]-' '[:upper:]_')
export "CC_$cc_key=musl-gcc" "CARGO_TARGET_${cargo_key}_LINKER=rust-lld"
export "CARGO_TARGET_${cargo_key}_RUSTFLAGS=-C target-feature=+crt-static"
```

Then build the CLI and test fixtures. Only the sandbox tests need `sandbox_probe`; it runs in place of the worker to check what the sandbox can access.

```bash
cargo build --profile fast -p dx
cargo build --release --locked -p dx-codemode-worker --target "$musl" \
  --bin dx-codemode-worker --example sandbox_probe
artifacts="$PWD/target/$musl/release"
install -m 755 "$artifacts/dx-codemode-worker" target/fast/

export DX_TEST_CODEMODE_WORKER="$artifacts/dx-codemode-worker"
export DX_TEST_CODEMODE_PROBE="$artifacts/examples/sandbox_probe"
DX_SANDBOX_TESTS=required cargo test --profile fast -p dx-sandbox --test codemode
```

Nix builds the probe as a separate test output, not part of the installed package. Live provider tests cost money; leave `DX_LIVE_TESTS` unset to skip them. Never run examples against real credentials in tests.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
