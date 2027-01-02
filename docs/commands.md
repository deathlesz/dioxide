# Commands

[Usage](../README.md) · [Authentication](authentication.md) · [Keybindings](keybindings.md) · [Sessions](sessions.md) · [Troubleshooting](troubleshooting.md)

`dx` with no subcommand starts the full-screen TUI. `dx --help` lists the CLI; `dx <command> --help` shows only the global options that apply to that command.

## Global options

Global options may appear before or after a subcommand. Subcommand help and generated completion scripts show only the global options that apply to that command; the table summarizes that scoped surface:

| Option | Effect | Shown on |
| --- | --- | --- |
| `--config <PATH>` | Explicit configuration layer overriding project/user/system files | TUI, `run`, `acp`, `telegram`, `models`, `skills`, `login`, `config show`, `config validate`, `doctor` |
| `--log <LEVEL>`/`DX_LOG` | Diagnostics level (`error`, `warn`, `info`, `debug`, `trace`) | Every command (including `acp`) and the TUI (TUI writes to `$XDG_STATE_HOME/dx/logs/dx.log`) |
| `--resume <ID>` | Resume an existing session by id | TUI, `run` |
| `--continue` | Resume the most recent saved session for this project; conflicts with `--resume` | TUI, `run` |
| `--mode coding\|plan` | Request a mode; only explicit input switches mode | TUI, `run`, `acp`, `telegram`, `config show`, `config validate` |
| `--model <route:model-id>` | Pin the model for this run | TUI, `run`, `acp`, `telegram`, `config show`, `config validate`, `doctor` |
| `--trust-project` | Trust this project's configuration for this invocation only. Use only with projects you trust. The decision is not saved. | TUI, `run`, `acp`, `telegram`, `models`, `skills`, `login`, `config show`, `config validate`, `doctor` |

`acp` and `telegram` show `--config`, `--log`, `--mode`, `--model`, and `--trust-project` (not `--resume` or `--continue`). `login` shows `--config`, `--log`, and `--trust-project` for every provider; `logout` shows `--log`. `sessions`, `usage`, `trust`, `completions`, and `config path`/`edit`/`init`/`set`/`unset` show only `--log` (plus their own subcommand options). `dx config --help` shows only `--log`; `config show` and `config validate` show `--config`, `--log`, `--mode`, `--model`, and `--trust-project`.

Scoping affects help and completion output only: global flags remain accepted at runtime for compatibility and are ignored by commands they do not affect.

## CLI commands

| Command | Purpose |
| --- | --- |
| `dx` | Full-screen TUI; requires stdin and stdout terminals. First launch on an unconfigured install opens guided setup. |
| `dx run [OPTIONS] [PROMPT]` | Headless single-prompt run; see [Headless runs](#headless-runs). |
| `dx telegram [--allow-user <ID>]…` | Foreground private bot; see [Telegram](telegram.md). |
| `dx acp` | Native Agent Client Protocol frontend over stdin/stdout for editors; see [ACP](acp.md). |
| `dx models [--json]` | List models available to the configured account. Contacts the provider/catalog endpoints. |
| `dx login <route> [--url URL]` | Sign in to `chatgpt`, `openrouter`, `opencode-go`, or `litellm`. `--url` is LiteLLM-only. See [Authentication](authentication.md). |
| `dx logout <route>` | Remove that route's saved credential (and LiteLLM gateway URL). Local only. |
| `dx sessions [--json]` | List saved sessions. |
| `dx sessions show <id> [--json]` | Show one saved session (Markdown by default, JSON with `--json`). Warns on stderr that transcripts are sensitive. |
| `dx sessions export <id> [--format markdown\|json] [--json]` | Export a transcript; explicit `--format` wins over `--json`. See [Sessions](sessions.md). |
| `dx sessions delete <id> [--yes]` | Delete one saved session with confirmation (required `--yes` without a terminal). Refuses active or unsafe sessions. |
| `dx sessions prune [--older-than DAYS] [--yes]` | Delete prompt-bearing saved sessions whose newest message is older than the cutoff (default 30 days). Skips active and unsafe storage with warnings. |
| `dx usage [--format text\|json] [--json] [--session ID] [--rebuild]` | Show or reconcile local token/cost usage totals offline. `--rebuild` reconciles totals with session journals and keeps ledger-only history. |
| `dx skills list [--json]` | List discovered skills. |
| `dx skills install <source> [--rev REV] [--subdir PATH] [--name NAME] [--project]` | Install a skill from a Git repository; `--project` installs under the project instead of user config. |
| `dx skills update <name> [--rev REV]` | Update a skill dx installed. |
| `dx trust list` | List projects with recorded trust decisions. |
| `dx trust revoke [path]` | Revoke trust for one project root (defaults to the current project); takes effect next run. |
| `dx config show` | Print effective settings with values and sources; credentials redacted; includes the trust decision and ignored settings. |
| `dx config path` | Print the user configuration path. |
| `dx config validate` | Validate the effective configuration offline; names an invalid file and exits 1. |
| `dx config edit` | Open the user config in `$VISUAL`/`$EDITOR`, creating it if needed. |
| `dx config init` | Create the user config owner-only from a commented template; refuses to overwrite. |
| `dx config set <key> <value>` / `dx config unset <key>` | Edit one scalar user setting, validating before writing and preserving comments/unrelated lines. |
| `dx doctor [--format text\|json] [--json]` | Diagnose sandbox, codemode, credentials, terminal, configuration, trust, and MCP; read-only for dx state. See [Troubleshooting](troubleshooting.md). |
| `dx completions <bash\|zsh\|fish>` | Print a shell completion script (`completion` is an alias). Reads no state or configuration. |
| `dx --version` / `dx --version --verbose` | Print version; `--verbose` also reports build revision, architecture, worker availability, and sandbox availability without starting a session or reading configuration. |

`--verbose` requires `--version`; `dx --verbose` alone is a usage error (exit 2). The verbose `revision` field comes from the short Git commit in the build checkout or the builder-supplied `DX_BUILD_REVISION` (Nix passes its source revision), falling back to `unknown` when neither is available. `worker` is inspected without launching it, and `sandbox` reflects `DX_SANDBOX`/Bubblewrap discovery.

## TUI slash commands

Type `/` in the composer for completions, or `?` for the command palette/search help. Commands with arguments validate before sending anything to the session.

| Command | Purpose |
| --- | --- |
| `/help` | Open the command palette |
| `/model [route:model-id]` | Choose or set the model |
| `/reasoning [level]` | Set reasoning effort; `Alt+E` opens the picker |
| `/show-reasoning` | Toggle display-only reasoning |
| `/plan`, `/code` | Request plan or coding mode (`Tab` toggles) |
| `/new` | Start a new session |
| `/resume [session-id]` | Open/resume a saved session; bare opens the session picker |
| `/fork` | Copy the active conversation into an independent session |
| `/compact [instructions]` | Cancel the target’s active turn and checkpoint completed work now. For example, `/compact preserve the DNS findings` focuses just this pass. Pending work and queued input remain available. Expand the **Compacted** row like a tool call to read the summary. Scrollback stays intact; the footer shows estimated context until the next usage report. |
| `/latest` | Jump to the latest transcript output |
| `/attach <path>` | Attach an image to the next prompt |
| `/btw <question>` | Ask a side question without adding it to the conversation |
| `/handoff` | Summarize the session and continue it in a new one |
| `/login [provider]`, `/logout <provider>` | Sign in or out of a route |
| `/onboarding` | Reopen guided first-run setup (continue with a saved sign-in or choose a provider, then select a default model), ending on the composer |
| `/process`, `/agents`, `/tasks`, `/mcp`, `/usage`, `/swarm` | Open activity drawers and panels |
| `/skill:<name> [value]` | Load an installed skill; optional value replaces `$ARGUMENTS` |
| `/quit` | Leave dx |

The TUI supports `/swarm` commands and active-swarm resume; `dx run` refuses them with terminal-interface guidance.

## Headless runs

`dx run` is the noninteractive frontend. Prerequisites: Linux with `dx` installed and a model selected via `--model`, `DX_MODEL`, or `provider.model` (or a resumed/continued session's saved model), plus a credential for that model's route (or `dx login`/environment variable). The TUI's remembered model file is never read by `dx run`.

```bash
# TUI (configured install) or setup via onboarding
dx

# Headless text run with an explicit model and credential
export OPENROUTER_API_KEY=...
dx run --model openrouter:anthropic/claude-sonnet-4 "fix the failing test"

# Versioned JSONL stream; one event object per line on stdout
dx run --model openrouter:anthropic/claude-sonnet-4 --format json "review the diff" > events.jsonl

# Read the prompt from stdin; --attach and --skill are repeatable
dx run --model openrouter:anthropic/claude-sonnet-4 - < prompt.md
dx run --model openrouter:anthropic/claude-sonnet-4 --attach screenshot.png --skill review "check this"
```

Options: `--format text|json` (default `text`), `--max-steps N`, `--attach PATH`, and `--skill NAME`. An unknown skill fails before a session or provider request.

### Output, errors, and exit codes

- **stdout** carries only the `dx run` result: streaming text, or versioned JSONL events (`v: 1`, one object per line). **stderr** carries diagnostics and startup errors.
- **Startup/preflight failures** (missing model, missing selected-route credentials, unknown skill, `/swarm` in headless, invalid usage): stdout is empty, stderr has one concise `dx: ...` line, exit code 2, and no new session is created (an existing resumed journal is left unchanged). For example: `dx: OpenRouter credentials are missing. Run dx login openrouter or set OPENROUTER_API_KEY.`
- **Mid-turn failures** (provider/authentication/network error after dispatch): text mode writes one `error: ...` line to stdout, JSON mode writes one `error` event in the versioned stream, stderr stays empty, and exit code is 1. The prompt and failed model attempt remain in session history with no invented assistant message.
- **Unanswered question:** `dx run` has no interactive question handler; an input-required finish exits 3. Ordinary children work, but active-swarm resume and `/swarm` require the TUI.
- **Signals:** `SIGHUP` exits 129, `SIGINT` 130, `SIGTERM` 143 after graceful cleanup and journal sync.

| Exit code | Meaning |
| --- | --- |
| 0 | Turn completed |
| 1 | Runtime failure (provider/network/storage/write) |
| 2 | Usage, configuration, model, credential, or headless-refusal error |
| 3 | Run needed interactive input (`input_required`) |
| 129 / 130 / 143 | Terminated by `SIGHUP` / `SIGINT` / `SIGTERM` |

Noninteractive tracing diagnostics default to `error`, so normal stderr stays quiet; use `--log warn`/`--log debug` or `DX_LOG` for tracing diagnostics. Startup configuration, trust, instruction, and skill warnings are still printed directly as `dx: warning: ...`; the TUI also warns when the planning sandbox is unavailable. ANSI formatting is enabled on a terminal stderr only (and disabled by `NO_COLOR`); redirected stderr is plain text. The TUI writes full-screen logs to `$XDG_STATE_HOME/dx/logs/dx.log` so they cannot overwrite the dashboard.

## ACP frontend

`dx acp` serves the Agent Client Protocol over stdin/stdout for editor clients. stdout carries only ACP JSON-RPC; diagnostics and warnings go to stderr. Sessions are ordinary dx sessions (journals, configuration, trust, tools, and policy through `dx-session`); their lifecycle is negotiated over ACP (`session/new`, `session/load` in v1, `session/resume`, `session/list`, `session/close`), so `--resume`/`--continue` are not used. Applicable global options are `--config`, `--log`, `--mode`, `--model`, and `--trust-project`. ACP v1 and experimental v2 are negotiated through the official SDK router; see [ACP](acp.md) for capabilities, limits, editor setup, trust, and troubleshooting.

## Shell completions

Generate completions for your shell from the same scoped help surface as `--help`:

```bash
dx completions bash
dx completions zsh
dx completions fish
```

The script is written to stdout; no configuration, credentials, or state are read or created. Install it according to your shell's completion directory or `eval` it in your shell profile.
