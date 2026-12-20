# dx

Breathe out code. A fast, Linux-first coding agent for the terminal, with a full-screen TUI and a headless CLI.

dx talks to [OpenRouter](https://openrouter.ai), OpenCode Go, and ChatGPT subscriptions through one merged model catalog. Coding mode edits files and runs commands without asking; plan mode explores in a read-only [Bubblewrap](https://github.com/containers/bubblewrap) sandbox.

> [!CAUTION]
> This is a personal project not intended for use anywhere outside my own machines. DO NOT USE THIS UNLESS YOU WANT YOUR PC BLOWN UP TO SMITHEREENS!
> Also it is a fully vibe-coded project, not a single line of code (or documentation for that matter) was written by me or any other human being (except this notice)!
> I have warned you.

## Install

Requires Linux. Plan mode and codemode need `bwrap` with user namespaces enabled (the Nix package includes `bwrap`; elsewhere install `bubblewrap`).

```bash
# prebuilt dx and companion worker (x86_64 / aarch64, glibc 2.35+ for dx)
curl -fsSL https://github.com/deathlesz/dioxide/releases/latest/download/install.sh | sh

# Nix
nix run github:deathlesz/dioxide
nix profile install github:deathlesz/dioxide

# Cargo (Rust 1.90+; direct tools, without the codemode companion)
cargo install --git https://github.com/deathlesz/dioxide dx

# Docker (project mounted at /work)
docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
```

`DX_VERSION` pins a release and `DX_INSTALL_DIR` changes the destination of the install script. For releases issued before the companion worker, use that release's tagged installer. Docker's default seccomp/AppArmor profiles can block Bubblewrap; plan-mode commands and codemode then fail closed rather than running unsandboxed. See [NixOS and Home Manager modules](docs/nix-modules.md).

Codemode requires the static `dx-codemode-worker` executable beside the real `dx` binary. The release installer, Nix package, and Docker image ship the pair. A plain `cargo install dx` does not install the companion; direct tools still work. For a full install from source, run these from the **same checkout** with Rustup, the native musl development tools (`musl-gcc`), and GNU binutils:

```bash
arch=$(uname -m)  # x86_64 or aarch64
gnu="$arch-unknown-linux-gnu"
musl="$arch-unknown-linux-musl"
rustup target add "$gnu" "$musl"
cc_key=$(printf '%s' "$musl" | tr '-' '_')
cargo_key=$(printf '%s' "$musl" | tr '[:lower:]-' '[:upper:]_')
export "CC_$cc_key=musl-gcc" "CARGO_TARGET_${cargo_key}_LINKER=musl-gcc"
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
export OPENROUTER_API_KEY=...
export OPENCODE_GO_API_KEY=...
dx login chatgpt                 # browser sign-in (eligible ChatGPT plan)
dx login openrouter              # or opencode-go: masked key entry, saved owner-only
dx logout <route>                # forget the saved credential
```

Environment keys always win over saved ones. Saved credentials live in `$XDG_STATE_HOME/dx/auth.json`. Over SSH, `dx login chatgpt` shows a URL to open locally; paste the final callback URL back into dx.

## Use

```bash
dx                                    # full-screen TUI
dx models                             # catalog with copyable pins, e.g. openrouter:<id>
dx run --model openrouter:<id> "fix the failing test"
dx run --format json "…" > events.jsonl   # versioned JSONL events
dx run - < prompt.md                  # prompt from stdin
dx sessions | dx usage | dx skills list | dx trust list
dx doctor                             # diagnose sandbox, credentials, terminal, config/trust, MCP
dx doctor --json                      # emit the versioned JSON diagnosis report
```

Models are always pinned as `route:model-id` (`openrouter`, `opencode-go`, `chatgpt`). Set a default with `provider.model` in config or `DX_MODEL`; headless runs require one.

`dx run` is one plain turn with ordinary child-agent delegation (including parallel members) and no interactive prompts. Swarms belong to the terminal interface: a `/swarm` prompt is a usage error in `dx run`, and resuming a session with an active swarm is refused before any session mutation, provider request, or worktree change. Finish the swarm with `/swarm finish` in the TUI first; finished swarm history resumes normally.

In the TUI:

| Key / command | Action |
| --- | --- |
| `Enter` / `Ctrl+Q` | Send / queue a follow-up while the agent works |
| `Tab`, `/plan`, `/code` | Switch plan and coding mode |
| `?` or `/help` | Searchable command palette |
| `/model`, `/reasoning` | Pick model and reasoning effort |
| `/sessions`, `/resume`, `/new` | Switch conversations |
| `/fork` | Fork the current conversation into a new session (needs at least one message) |
| `Esc` `Esc` | Rewind to an earlier user prompt: choose with `↑`/`↓` or `k`/`j`, `Enter` truncates from that prompt and refills the composer, `Esc` cancels |
| `/attach`, `@path` | Attach an image / mention a file |
| `/btw <question>` | Side question that never enters the conversation |
| `/handoff` | Summarize and continue in a fresh session |
| `/agents` | Browse subagents. ↓ opens the active swarm board or otherwise subagents. |
| `/process` | Browse processes; Enter shows output, s requests a stop. Use `/process list`, `view <id>` or `stop <id>` directly. |
| `/usage` | On-demand local usage panel for the current session or all time |
| `/swarm <task>` | Start a swarm of coordinated members |
| `/tasks`, `/mcp` | Inspect your task list and MCP servers |
| `/login [provider]`, `/logout <provider>` | Search and choose a provider with `/login`, or sign in directly with `openrouter`, `opencode-go` or `chatgpt`. `/logout` removes the named credential. |
| `↑` / `↓` | Recall earlier prompts |

Use Tab/Right and Shift+Tab/Left to browse usage pages; `s` switches scope without changing pages. `/usage` reads local measurements without contacting a provider: **Session** covers the current session's resumed history and attributable child agents, and **All time** covers every locally recorded session across projects. Agent and purpose rows are separate dimensions, not additive totals. Overview shows percentage used and reset times for the selected subscription’s reported windows (5h, weekly, monthly). OpenCode Go uses its key; ChatGPT requires separate usage authorization. OpenRouter is not queried. Missing readings stay `—`, never zero; context shares are serialized UTF-8 byte estimates, not billed tokens or dollars, and speed uses only measured generation windows.

In **All time → History**, use `[` and `]` to move one week at a time and `t` to return to this week. Each UTC week runs Monday–Sunday. Bar heights compare daily input plus output tokens against the busiest day that week. Performance shows estimated context composition by text size, not billed tokens.

For optional ChatGPT limits, sign in with dx and supply a ChatGPT backend access token via `DX_CHATGPT_USAGE_TOKEN` and, for a specific workspace, `DX_CHATGPT_ACCOUNT_ID`. Use the same account as your dx login. The meters reflect the supplied token, not necessarily your inference account. dx does not read Codex credentials or refresh this separate token; replace it and restart dx when it expires. Never use an OpenAI API key or a refresh token here.



## Diagnostics

`dx doctor` independently checks Bubblewrap usability (including a trivial
sandbox probe), credential sources and a read-only ChatGPT status, terminal
capabilities and image protocol, configuration layers and project trust, and
reachability of resolved MCP servers. One failed check never hides the others.
Plain output is one `PASS`/`WARN`/`FAIL`/`SKIP` row per check; `--json` (or
`--format json`) writes a `schema_version: 1` report to stdout and keeps
diagnostics on stderr. Exit status is `0` when every check passes, warns, or is
skipped, `1` when any check fails, and `2` for invalid CLI usage. Doctor never
writes `auth.json` or `trust.json`, reports `--trust-project` as one-run, and
starts only resolved MCP servers (coding mode, configured timeout and proxy)
before stopping them. Credential sources are reported as `environment`,
`stored`, or `missing`; key values, tokens, and MCP response bodies are never
printed.

By default dx logs warnings and failures. The TUI writes privately to
`$XDG_STATE_HOME/dx/logs/dx.log` (normally `~/.local/state/dx/logs/dx.log`)
starting with the first record. Headless diagnostics go to stderr, not the
JSON event stream on stdout.

```sh
dx --log info                     # startup, turns and completion
DX_LOG=debug dx                   # include provider, tool and journal timings
dx --log 'warn,dx_core=debug'     # focus on agent steps
```

Look for the same `request_id` across a model request and its tool calls.
A failed request includes a category and `elapsed_ms`. Step diagnostics omit
conversation text, tool arguments, results, credentials and provider bodies.
Filters apply to dx targets only, not dependency wire logs.

## Safety

- **Coding mode is autonomous.** No approval prompts and no sandbox: tools run with your privileges. Your safeguards are the mode you pick and where you launch dx.
- **Plan mode cannot write.** File tools are blocked and shell commands run in Bubblewrap with a read-only host, a throwaway `/tmp`, and no network. If the sandbox cannot start, plan mode errors instead of falling back. Reads are not confined: the model can read anything your user can.
- **Project trust.** A project's `.dx/config.toml` cannot set the provider endpoint or model, skill paths, MCP servers, a notify command, coding mode, or compaction timing until you trust it. The TUI asks; `dx run` ignores those settings with a warning (`--trust-project` trusts for one run). Decisions are bound to the config file's hash; see `dx trust list` and `dx trust revoke`.
- **Credentials** stay out of config, logs, and journals. MCP settings name environment variables, never values.

The full list of guarantees and non-guarantees is in [docs/design.md](docs/design.md) (D16).

## Configure

Settings are TOML, merged highest-first: CLI flags, environment (`DX_MODEL`, `DX_MODE`, …), `--config <file>`, `<project>/.dx/config.toml`, `~/.config/dx/config.toml`, `/etc/xdg/dx/config.toml`, defaults.

```toml
[provider]
model = "openrouter:anthropic/claude-sonnet-4"

[agent]
mode = "coding"            # or "plan"
reasoning_effort = "high"

[network]
proxy = "http://proxy.example.net:3128"  # optional; defaults to "env"

[tools]
disabled = ["recall"]

[mcp.servers.linear]
url = "https://mcp.linear.app/mcp"
bearer_token_env = "LINEAR_TOKEN"   # env var name, never the token
plan = "read-only"                  # allow in plan mode
```

The full option list is in [docs/nix-modules.md](docs/nix-modules.md#options). State (sessions, usage measurements, trust, logs) lives in `$XDG_STATE_HOME/dx` (`~/.local/state/dx`). At launch, dx loads `$XDG_CONFIG_HOME/dx/AGENTS.md` (default `~/.config/dx/AGENTS.md`) separately from project instructions. For the project, dx walks from the launch directory up to the Git root, checking `AGENTS.md` before `CLAUDE.md` in each directory; the first usable file wins. Outside Git it checks only the launch directory.

### Automatic compaction

dx summarizes older history before a request would overrun the model's context window. `[agent.compaction]` starts that earlier, globally or for exact models:

```toml
[agent.compaction]
threshold_percent = 80           # once ~80% of the window is estimated in use

[agent.compaction.models]
"opencode-go:deepseek-v4.1-flash" = 70
"openrouter:deepseek/deepseek-v4.1-flash" = 100
```

Percentages are integers from 1 to 100 and apply to the same estimated input dx already measures. dx compacts at whichever comes first, the configured share of the window or the built-in reserve trigger, so this only moves the trigger earlier: the recent suffix kept verbatim, the reserve, the safe-cut rule, and everything sent to the provider stay as they are. `100` makes a model ignore a global earlier trigger; it never disables compaction, and a crossing with no safe cut is ignored rather than forcing a summary.

Keys are exact canonical `route:model-id` pins (`openrouter`, `opencode-go`, `chatgpt`): no bare id, alias, or wildcard, and the pin need not appear in the catalog. The global value and each key merge independently, highest first through `--config`, a trusted project, then user config, and an exact entry for the active route and model wins over the global value. The same model id on another route never matches. Only user config, `--config`, or a trusted project may set `[agent.compaction]`, and an empty table grants nothing; a system or untrusted project layer is ignored with a warning.

Child agents and swarm members compact their own context the same way, at the window of the model they run and on the route that pays for their requests (the one their profile pins, or the parent's when they inherit), so a percentage set for a model applies to a member running it too. A member's summary and the records of when it compacted stay in that member's own journal, and a resumed member continues from the latest summary its journal still covers.

### Outbound HTTP proxy

Set `[network] proxy` in your user config, a trusted project's config, or an explicit `--config` file (in order of increasing precedence). System and untrusted project values are ignored. Use:

- `"env"` (or omit the setting) for reqwest's usual `HTTP_PROXY` and `HTTPS_PROXY` by **destination** scheme, `ALL_PROXY` fallback, and `NO_PROXY` bypasses, including lowercase variants.
- A credential-free `http://`, `https://`, `socks4://`, `socks4a://`, `socks5://`, or `socks5h://` URL for one proxy for both HTTP and HTTPS destinations. The scheme identifies the **proxy** protocol: an HTTP proxy can tunnel an HTTPS destination via CONNECT. SOCKS4a and SOCKS5h resolve destination names at the proxy. This overrides ambient proxy addresses but still honors `NO_PROXY`/`no_proxy`. A failed proxy request does not fall back to direct.
- `"direct"` to ignore the proxy environment entirely.

Use runtime proxy environment variables in `"env"` mode if your proxy needs authentication and reqwest supports it. Never put proxy credentials in TOML or Nix. dx uses bundled Mozilla roots for HTTPS, not host-installed enterprise CAs.

This covers provider requests and catalogs, ChatGPT sign-in and refresh (including JWKS), and remote HTTP MCP in both modes. Credentialed plaintext MCP to a literal loopback IP is always direct. The external sign-in browser, incoming callback, Git, shell tools, and stdio MCP are unaffected.

## Skills, MCP, and subagents

- **Skills** are directories with a `SKILL.md`, loaded on demand (`/skill <name>`). Put them in `<project>/.dx/skills` or `~/.config/dx/skills`, or install from Git with `dx skills install`. dx also discovers contained skills in `<project>/.agents/skills`, but does not manage installs there. Pass an optional value with `/skill <name> <value>`: it replaces `$ARGUMENTS` in the skill body. A skill without that placeholder rejects a value instead of sending it as a prompt.
- **MCP** tools (local stdio or remote Streamable HTTP) appear as `mcp__<server>__<tool>`. Servers still start at launch, but dx sends tool schemas on demand after the model calls `tool_search`. For eager schemas, set `lazy_mcp = false` under `[tools]` in user config or `--config`. `/mcp` still lists discovered tools.
- **Subagents** (`spawn_agents`) run in parallel with their own context. A member runs a turn, reports when it ends, and sleeps without spending anything until you steer it (`agent_steer`), change its model (`agent_update`), or remove it (`agent_remove`). Built-in roles: `general`, `researcher`, `reviewer`, `architect`, `verifier`, and `implementer`, which works in its own Git worktree. A child keeps the mode it was started in, so switching modes later never changes what a running or sleeping child may do. dx never merges or commits child work. Override roles under `[agents.roles.<name>]`.

### Compose tool calls with codemode

The model can use `codemode` to combine any tool dx offers in one model call: files, shell and managed processes, MCP, `recall`, skills, tasks, the swarm board, and subagents. It supplies `{"code":"..."}`, an async JavaScript function body. `tools.search(query)` finds up to three matches without activating MCP schemas; `tools.schema(name)` returns a tool's exact schema or `null`; `tools.call(name, args)` returns `{status, content, truncated, images, metadata}`. `metadata` is the tool's own structured output (a background process id, for example), available to the script only. Image entries only describe MIME types; use direct `read_file` to see an image.

Read files concurrently and return a small excerpt from each:

```js
const files = await Promise.all(
    ["README.md", "Cargo.toml"].map(path => tools.call("read_file", {path}))
);
return files.map(({status, content}) => ({status, excerpt: content.slice(0, 500)}));
```

In Coding mode, read before attempting an exact edit:

```js
const path = "settings.toml";
const read = await tools.call("read_file", {path});
if (read.status !== "ok") return {status: read.status};
if (!read.content.includes("enabled = false")) return "No edit needed";
const edit = await tools.call("edit_file", {
    path,
    edits: [{old_text: "enabled = false", new_text: "enabled = true"}],
});
return {status: edit.status, detail: edit.content.slice(0, 1000)};
```

Each call has the script's wall budget (`[tools] codemode_timeout_ms`, default 300 seconds), 32 nested call attempts, and a 32 KiB explicit-return limit. Source and per-call JSON arguments are capped at 64 KiB; schemas and each nested text result are capped at 32 KiB. Up to eight read-only calls can overlap. An MCP call can overlap only if its server is trusted for plan mode and the tool declares `readOnlyHint: true`. All other calls are exclusive and ordered. Await all requests. Scripts have no shell of their own, no host I/O, imports, or persistent state. Plan mode keeps its boundary: mutating targets are absent, and a nested shell runs in the same sandbox as a direct one.

Start a long build in the background, note what it has produced so far, and track the follow-up in the same call. A script has no timers, so it hands back the id and the model polls it later:

```js
const build = await tools.call("bash", {command: "cargo build 2>&1", background: true});
const id = build.metadata?.process_id;
if (!id) return build;
const so_far = await tools.call("process_output", {process_id: id});
const task = await tools.call("task_create", {title: `watch the build (${id})`});
return {process: id, tail: so_far.content.split("\n").slice(-5), task: task.content.slice(0, 200)};
```

`bash` with `background: true` returns the managed process id in `metadata`, so a script can start work, read it, and register the follow-up without a round trip through the model. If the reply is too large, `process_output` keeps the newest bytes that are still in the process buffer. `agent_wait`, `process_wait`, `ask_user_question`, and `present_plan` stay direct-only: the first two would sit out the whole script, and the last two belong to the user's screen rather than to a script.

`codemode` is available by default when there is an eligible target, independently of `lazy_mcp`. Children can only use their own allowed tools and can explicitly exclude codemode with `-codemode`. To turn it off, set `disabled = ["codemode"]` under `[tools]`. If Bubblewrap or the worker cannot start, use direct tools; dx never runs the script unsandboxed. Direct tool calls and `tool_search` are unchanged. Nested calls are journaled under the outer call and expandable with **Ctrl-O**; a running nested call streams its live output into that row, and JSONL v1 start/result events carry the optional `parent_call_id`. Text output shows nested names and statuses, not their payloads.

## Swarms

`/swarm <task>` in the terminal interface makes the conversation a coordinator and splits the task across named, long-lived members that coordinate on a shared board. A live swarm locks the mode: `/swarm finish` first, then switch. Headless `dx run` refuses `/swarm` commands and active-swarm resume with guidance to the terminal interface; use `dx run` for plain turns and ordinary child agents only.

```text
/swarm audit the retry path and fix what it finds
```

The coordinator posts each member's brief to the board and delegates over it. Every `spawn_agents` entry joins the swarm while one is live, so `name`, `count`, and `brief` decide the roster.

- **Addressing.** `@name` and `@group` message a member from the composer, and `@all` addresses everyone while a swarm is live. `↓` with a one-line draft (when prompt history does not take it) opens the board. `/swarm` and `/swarm board` start on Posts. Tab/Right and Shift+Tab/Left switch between Posts and Members. Press `p` to filter posts or `Enter` to read a post or open a member’s conversation.
- **Budget.** `[swarm] budget_usd` (default `5`) or `/swarm --budget <usd>` caps the coordinator's and the members' spend. `/swarm budget <usd>` raises it; on exhaustion dx posts once and every member pauses after its current step.
- **Landing.** Worktree members are cut from the swarm's own integration branch (`dx/<session>/swarm-<name>`) and land on it with `swarm_land`, which commits, rebases, fast-forwards, and posts the landing — with the optional `report` the member adds for anything the summary cannot carry — to the board for `@coordinator`. A conflict aborts with the files named; the user's checkout, branch, and index are never touched, and no worktree or branch is ever deleted.
- **Ending.** `/swarm finish` marks the members removed, keeps their worktrees and branches, and reports where the integration branch is so you can review and merge it yourself.

## Development

`dx-session` owns the bounded session runtime, provider composition, journals,
member lifecycles and swarm coordination. `dx-tui` and `dx-headless` consume
the same controller and event stream. The TUI owns interactive controls and
rendering; headless owns text and JSONL output, signals and exit policy.
`dx` parses the CLI, handles startup interaction and diagnostics, and chooses
the frontend. Inspect the normal, build and development dependencies with:

```bash
for crate in dx-core dx-session dx-tui dx-headless; do
  cargo tree --locked -p "$crate" --edges normal,build,dev --prefix none --depth 100
done
```

Neither core nor session may depend on a frontend or the binary, and core
must not depend on session. Each frontend must depend directly on session
(check with `--depth 1`), never on its sibling or the binary.

See [AGENTS.md](AGENTS.md) for build, test, and conventions, and [docs/design.md](docs/design.md) for behavior specs. The default suite is hermetic; the live provider tests in `crates/dx/tests/live.rs` talk to the real providers and spend real money, so they only run with `DX_LIVE_TESTS=1` (see AGENTS.md).

To enable the repository's pre-commit hook, run `git config --local core.hooksPath .githooks`. It checks staged whitespace and, when staged changes affect Rust or Cargo, runs `cargo fmt --check` and Clippy on workspace libraries, binaries, and tests without running the tests. Cargo checks your working tree, including unstaged edits. Enable this only if you are not already using a custom hook path; the full suite still runs in CI.

For codemode with a native development build, stage the static worker beside the `dx` you actually run. For example, after building the worker above:

```bash
musl="$(uname -m)-unknown-linux-musl"
cargo build --profile fast -p dx
install -m 755 "target/$musl/release/dx-codemode-worker" target/fast/
target/fast/dx
```

With the Nix toolchain, you can get the worker from `nix build --no-link --print-out-paths .#dx` instead (look in that output's `bin/`). For required Bubblewrap tests, build the static probe as well (`cargo build --release -p dx-codemode-worker --target "$musl" --example sandbox_probe` with the musl toolchain above). Set `DX_SANDBOX_TESTS=required` and point `DX_TEST_CODEMODE_WORKER` and `DX_TEST_CODEMODE_PROBE` at the two artifacts. The last two variables are for test harnesses only.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
