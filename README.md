# dioxide (dx)

Breathe out code. A blazingly fast :fire:, Linux-first coding agent for the terminal.

> [!CAUTION]
> This is a personal project not intended for use anywhere outside my own machines. DO NOT USE THIS UNLESS YOU WANT YOUR PC BLOWN UP TO SMITHEREENS!
> Also it is a fully vibe-coded project, not a single line of code (or documentation for that matter) was written by me or any other human being (except this notice)!
> I have warned you.

## Install

Requires Linux. Plan mode and codemode need `bwrap` with user namespaces enabled (the Nix package includes `bwrap`; elsewhere install `bubblewrap`).

```bash
# prebuilt dx and companion worker (x86_64 / aarch64, glibc 2.35+ for dx)
# Optional: DX_VERSION (default: latest), DX_INSTALL_DIR (default: ~/.local/bin)
curl -fsSL https://github.com/deathlesz/dioxide/releases/latest/download/install.sh | sh

# Nix
nix run github:deathlesz/dioxide
nix profile install github:deathlesz/dioxide

# Cargo (Rust 1.90+; no codemode worker)
cargo install --git https://github.com/deathlesz/dioxide dx

# Docker (project mounted at /work)
docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
```

Docker's default namespace restrictions can prevent Bubblewrap from starting, leaving plan-mode commands and codemode unavailable; use direct tools instead.

Codemode looks for a static `dx-codemode-worker` beside the real `dx` binary. The installer, Nix and Docker ship both. Cargo installs only `dx`.

To build both from one checkout, install Rustup and your distro's musl tools (`musl-gcc`):

```bash
arch=$(uname -m)  # x86_64 or aarch64
gnu="$arch-unknown-linux-gnu"
musl="$arch-unknown-linux-musl"

rustup target add "$gnu" "$musl"

cc_key=$(printf '%s' "$musl" | tr '-' '_')
cargo_key=$(printf '%s' "$musl" | tr '[:lower:]-' '[:upper:]_')
export "CC_$cc_key=musl-gcc" "CARGO_TARGET_${cargo_key}_LINKER=rust-lld"
export "CARGO_TARGET_${cargo_key}_RUSTFLAGS=-C target-feature=+crt-static"

cargo build --release --locked -p dx --target "$gnu"
cargo build --release --locked -p dx-codemode-worker --target "$musl"

mkdir -p "$HOME/.local/bin"

install -m 755 "target/$musl/release/dx-codemode-worker" "$HOME/.local/bin/"
install -m 755 "target/$gnu/release/dx" "$HOME/.local/bin/"
```

## Sign in

Set a key for at least one route, or sign in with a ChatGPT subscription:

```bash
export LITELLM_API_KEY=...
export OPENROUTER_API_KEY=...
export OPENCODE_GO_API_KEY=...
dx login chatgpt                 # browser sign-in (eligible ChatGPT plan)
dx login litellm                 # or openrouter / opencode-go: masked key entry, saved owner-only
dx login litellm --url https://gateway.example.com   # save the LiteLLM gateway URL too
dx logout litellm                # forget the saved key and URL (any route works)
```

Environment keys always win over saved ones. Saved credentials live in `$XDG_STATE_HOME/dx/auth.json`. Over SSH, `dx login chatgpt` shows a URL to open locally; paste the final callback URL back into dx.

The LiteLLM route needs a gateway URL and a key. `LITELLM_BASE_URL` wins over the URL saved with `dx login litellm`, then `provider.litellm_base_url` in config, then `http://localhost:4000/v1`. Use `https://` for a remote gateway; a bare `host:port` defaults to `http://`. `dx login litellm` prompts for the URL (blank keeps the current effective URL) and then the masked key; piped stdin without `--url` reads only the key.

## Use

```bash
dx                                    # full-screen TUI
dx models                             # catalog with copyable pins, e.g. openrouter:<id>
dx --model openrouter:anthropic/claude-sonnet-4   # start the TUI on a chosen pin
dx run --model openrouter:anthropic/claude-sonnet-4 "fix the failing test"
dx run --format json "review the diff" > events.jsonl
dx run - < prompt.md
dx sessions
dx usage
dx skills list
dx trust list
dx doctor --json                      # omit --json for plain text
```

`--model` is a global option. For `dx run`, choose a model with `--model`, `DX_MODEL` or `provider.model`, or resume a session with a saved model. The prefix (`litellm`, `openrouter`, `opencode-go` or `chatgpt`) selects the account to bill.

The TUI starts with the explicit model (`--model`, `DX_MODEL` or `provider.model`), else a resumed session's saved model, else the last model you selected in the TUI (`$XDG_STATE_HOME/dx/last_model.json`) when that route is authenticated, else no model. There is no built-in default model and no cross-route auto-pick; pick one with `/model`. Headless runs never read the remembered file: a new run requires a configured model, and a resume without one uses only the session's saved pin.

## Configure

Settings are TOML, merged highest-first: CLI flags, environment (`DX_MODEL`, `DX_MODE`, …), `--config <file>`, `<project>/.dx/config.toml`, `~/.config/dx/config.toml`, `/etc/xdg/dx/config.toml`, defaults.

```toml
[provider]
model = "openrouter:anthropic/claude-sonnet-4"  # choose a pin from dx models
# litellm_base_url = "http://localhost:4000/v1"  # LiteLLM gateway; default shown

[agent]
mode = "coding"            # or "plan"
reasoning_effort = "high"

[network]
# proxy = "http://proxy.example.net:3128"  # defaults to "env"

[tools]
disabled = ["recall"]

[mcp.servers.linear]
url = "https://mcp.linear.app/mcp"
bearer_token_env = "LINEAR_TOKEN"   # env var name, never the token
# plan = "read-only"                # only for a trusted read-only server
```

Put the model and proxy in your user config. dx ignores them in system and untrusted project config. `provider.litellm_base_url` is accepted from system and trusted project config too. `--trust-project` trusts the current project config for one run.

**Coding mode runs commands without a sandbox or approval.** Plan mode blocks local edits but can still read sensitive files. Only mark an MCP server read-only if you trust it.

See the full [configuration reference](docs/configuration.md), [Nix options](docs/nix.md#options), and [behavior](docs/design.md). Sessions, usage and trust data live under `$XDG_STATE_HOME/dx` (usually `~/.local/state/dx`).

### Automatic compaction

dx can summarize older messages to make room for a reply. This costs a model request. Use `/compact` to compact immediately, or set an earlier trigger globally or per model; `100` cancels the early trigger, not compaction.

```toml
[agent.compaction]
threshold_percent = 80           # once ~80% of the window is estimated in use

[agent.compaction.models]
"opencode-go:deepseek-v4.1-flash" = 70
"openrouter:deepseek/deepseek-v4.1-flash" = 100
```

### Outbound HTTP proxy

Set `network.proxy` to `"env"` (default), `"direct"` (ignore proxy variables), or a credential-free HTTP(S) or SOCKS4/4a/5/5h URL. Explicit proxies still honor `NO_PROXY`. This covers providers, ChatGPT sign-in and remote MCP, not shell commands.

## Tools

- **Skills:** Put `SKILL.md` in a named directory under `.dx/skills` or `~/.config/dx/skills`. Installed skills appear as `/skill:<name>` in the palette and composer suggestions; run `/skill:<name> [value]` and the value replaces `$ARGUMENTS`. dx also reads project `.agents/skills` but never installs there.
- **MCP:** `/mcp` lists tools. Servers start at launch. By default, the model gets their schemas after calling `tool_search`. Set `tools.lazy_mcp = false` in user config or `--config` to send them up front.
- **Codemode:** The model can combine tool calls in a sandboxed script. The calls keep the caller's permissions. Without Bubblewrap or the worker, use direct tools. Disable it with `tools.disabled = ["codemode"]`.
- **Subagents:** `spawn_agents` starts members with separate contexts. They keep their starting mode and sleep between turns. Override roles under `[agents.roles.<name>]`.

## Swarms

In the TUI, try `/swarm audit the retry path and fix what it finds`. Members coordinate on a shared board. Run `/swarm finish` before switching modes.

Outside a swarm, integrate isolated worktrees yourself. In a swarm, `swarm_land` commits a member's changes and rebases them onto a separate integration branch. It doesn't update your checkout.

## Development

See [guidelines](docs/guidelines.md), [architecture](docs/architecture.md), [behavior](docs/design.md), and [AGENTS.md](AGENTS.md) for the docs and repo-skills index. The optional pre-commit hook checks whitespace and, for Rust or Cargo changes, formatting and Clippy. Enable it with `git config --local core.hooksPath .githooks` unless you already use custom hooks.

For a local build, use the musl environment from [Install](#install). Only the sandbox tests need `sandbox_probe`. It runs in place of the worker to check what the sandbox can access.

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

Nix builds the probe as a separate test output, not part of the installed package. Live provider tests cost money. Leave `DX_LIVE_TESTS` unset to skip them.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
