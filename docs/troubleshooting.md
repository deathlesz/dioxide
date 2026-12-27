# Troubleshooting

[Usage](../README.md) · [Installation](installation.md) · [Authentication](authentication.md) · [Configuration](configuration.md) · [Sessions](sessions.md)

Start with `dx doctor` (add `--json` for the versioned report). It diagnoses independently and keeps going when one check fails. It is read-only for dx state: it never writes `auth.json` or `trust.json` and never refreshes credentials. It can start configured MCP servers in coding mode and stops them before returning. Plain output uses `PASS`, `WARN`, `FAIL`, and `SKIP`; exit code is 0 for pass/warn/skip, 1 if any check fails, and 2 for usage errors.

Checks appear in this order: `sandbox`, `codemode`, `credentials`, `terminal`, `config`, `trust`, `mcp`. `doctor --json` emits `{ "schema_version": 1, "ok": bool, "checks": [...] }`.

## Common errors

### "the full-screen interface needs a terminal"

```text
dx: the full-screen interface needs a terminal; use `dx run` for headless execution
```

Bare `dx` requires stdin/stdout terminals. For scripts and pipes, use `dx run` with an explicit or configured model. A non-interactive bare launch does not create onboarding state.

### No model configured

```text
dx: no model is configured: pass --model, set DX_MODEL, or set `provider.model` in a dx configuration file
```

Exit code 2 in `dx run`; no session or provider request is created. There is no built-in default model and no cross-route auto-pick. Choose a model with `dx --model ...` (or `DX_MODEL`/`provider.model`), or select one in the TUI with `/model` or onboarding. Headless runs never read the TUI's remembered `last_model.json`; a resumed/continued session can use its saved pin.

### Missing credentials

```text
dx: OpenRouter credentials are missing. Run dx login openrouter or set OPENROUTER_API_KEY.
dx: OpenCode Go credentials are missing. Run dx login opencode-go or set OPENCODE_GO_API_KEY.
dx: LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.
dx: ChatGPT credentials are missing. Run dx login chatgpt.
```

`dx run` checks the selected route before starting a turn (exit 2, empty stdout, no provider request; a new run creates no session, and a resumed journal is left unchanged). A missing credential never falls back to another route. Run `dx login <route>` or set the route's environment variable; an environment key always wins over a saved key. `dx doctor` reports missing route credentials with the same guidance, or lists which configured routes are present and warns with `missing optional provider credentials: ...` when some are absent and no model is selected. If `auth.json` is malformed, the error names the file rather than partially using it; fix or delete it and log in again. To remove saved credentials, see [Authentication](authentication.md#remove-credentials-and-revoke-access).

### Configuration errors and ignored settings

```text
dx: invalid configuration in /path/to/config.toml: ...
dx: invalid configuration: ...
```

Wrong types, invalid values, and malformed TOML fail startup or `dx config validate` (exit 1) and name the file. Unknown top-level sections warn; unknown keys inside a known section are ignored. `dx config show` lists effective values and their sources and adds an `Ignored settings:` section for configuration warnings (restricted values, unknown sections, and ignored keys). `dx config validate` repeats warnings on stderr while printing `configuration is valid` and the trust line. `dx config edit`/`init`/`set`/`unset` are offline and preserve comments; `set`/`unset` only accept scalar keys.

Project trust warnings look like:

```text
dx: warning: ignoring `provider.model` from project configuration /path/.dx/config.toml: only user configuration, --model, DX_MODEL, an explicitly selected --config file, or a trusted project may choose the model and the credential that pays for it
```

or `... project configuration is restricted` when the trust store is unreadable. Headless runs warn and ignore restricted values instead of prompting. Run `dx config show` to see the active trust decision and ignored values, `dx doctor` for the trust check (state, config hash, required keys, effective state), or run interactively to trust the project. `--trust-project` trusts only the current invocation and is never saved; use it only with projects you trust. Changing the project config invalidates recorded trust. Revoke with `dx trust revoke [path]`.

### Sandbox failures

```text
dx: warning: the planning sandbox is unavailable; plan-mode shell commands will fail closed
```

In the TUI this warning appears when Bubblewrap discovery fails; coding-mode tools still work and plan mode fails closed. `dx doctor` reports the `sandbox` check with reasons:

| Reason | Meaning / fix |
| --- | --- |
| `disabled` | `DX_SANDBOX=disabled`; unset it to use Bubblewrap. |
| `missing` / `unsupported` / `launch_failed` | Install `bubblewrap` (`bwrap`) or check it can execute on this host. |
| `namespaces_denied` | Unprivileged user namespaces are blocked (AppArmor or container profile); enable them or run outside the restricted container. |
| `scratch_unwritable` | `/tmp` and `/var/tmp` scratch could not be written inside the sandbox. |
| `project_unreadable` | The project directory could not be read inside the sandbox. |
| `writes_allowed` | Isolation did not reject a host write; stop using plan mode until Bubblewrap works. |
| `probe_timeout` / `probe_failed` | The probe did not finish or exited unexpectedly; see the bounded detail. |

The check verifies project reads, scratch writes, and host-write rejection rather than only startup. Docker's default namespace restrictions commonly cause `namespaces_denied`; on Ubuntu 24.04 AppArmor restricts user namespaces until enabled (`sysctl kernel.apparmor_restrict_unprivileged_userns=0`). See [Sandboxing](sandboxing.md).

### Codemode worker problems

`dx doctor` checks codemode independently of the shell probe whenever Bubblewrap discovery/launch succeeds, including after a generic or filesystem planning-probe failure (except when Bubblewrap is missing, unsupported, cannot launch, namespace setup is denied, or the sandbox is disabled, in which case it reports SKIP):

- `codemode worker is missing` (`WARN`, `missing_worker`): install `dx-codemode-worker` beside the real `dx` executable from the same build (the installer, Nix, and Docker include it), or set `tools.disabled = ["codemode"]`. Direct tools remain available.
- `codemode worker is unusable` / `incompatible` / `could not start in the sandbox` / `sandboxed codemode probe failed` / `timed out` (`FAIL`, exit 1): replace the worker with the matching one from this `dx` build, or disable codemode. An incompatible worker reports the expected and found protocol versions.
- `codemode is disabled by tools.disabled` (`SKIP`, `disabled`): configured off.

`dx --version --verbose` also reports whether the companion worker is available or the reason it is unusable, without launching it.

### Terminal and image issues

`dx doctor` classifies non-TTY stdout as a headless environment (`PASS`, no warnings). On an interactive terminal it warns when stdin is not a terminal, `TERM` is unset, or `TERM=dumb` (`terminal` check detail lists `stdin is not a terminal`, `TERM is unset`, or `TERM is dumb`). Set a supported `TERM` (for example `xterm-256color`) for the TUI.

Image previews probe terminal graphics support once after entering raw mode and fall back to environment detection and `halfblocks` when unavailable or unsupported. `DX_IMAGE_PROTOCOL=kitty|sixel|iterm2|halfblocks` skips the probe and sets the protocol explicitly; under tmux, graphics are only enabled when the decision matches tmux passthrough support.

### MCP failures

`dx doctor` reports each configured server as `ready`, `skipped`, or `failed` with sanitized errors (no raw response bodies or tokens). A server marked `plan = "read-only"` is still remote-controlled; local planning servers get no `pass_env`. Check the server executable/URL, `cwd`, `pass_env` names (a listed unset variable is an error), and `bearer_token_env`/`headers` variable names. OAuth-requiring servers report that dx does not implement interactive OAuth; configure a static token with `bearer_token_env` instead. Interactive `/mcp` can stop and resume servers; a mode change rebuilds connections and refuses if local shutdown cannot be confirmed.

### Session errors

- `dx: no saved sessions to continue for <project-root>` — `--continue` found no session for the current project root (exit 1).
- `--continue`/`--resume` together: clap rejects the conflict with a usage error.
- `session \`<id>\` does not exist`, `invalid session id`, `unsafe session storage path`, `session journal is corrupt at line N: ...`, `session journal is empty or its header is missing` — resume/show/export refuse damaged or unsafe storage instead of guessing. Inspect with `dx sessions show <id>` or remove the bad session directory manually if it is not needed; symlinked session directories and journals are never followed.
- `session \`<id>\` is active in another dx process; close it before deleting` — `delete`/TUI delete refuses active sessions; `prune` warns `skipping active session <id>` and continues. Close the session or wait for it to finish.
- `refusing to continue without confirmation; pass --yes when stdin is not a terminal` — destructive `sessions delete`/`prune` require a terminal prompt or `--yes`.
- `To resume this session: dx --resume <id>` is printed on TUI exit, never by headless runs.

See [Sessions](sessions.md#rewind) for rewind behavior and [Keybindings](keybindings.md) for how to open rewind or pickers.

### Provider errors

Provider failures show the documented JSON `error.message` when the response parses into the provider's error envelope; unstructured bodies (for example an HTML error page) and missing fields fall back to a generic `provider returned HTTP <status>` message instead of echoing the body. OpenCode Go's `GoUsageLimitError` is classified as `Quota exhausted`, and route labels use display names such as `ChatGPT`, `OpenCode Go`, and `LiteLLM`. The full redacted error response is written to the diagnostic log at `warn` level.

### Headless output and diagnostics

Expected user errors are concise: startup/preflight failures print one `dx: ...` line to stderr, leave stdout empty, exit 2, and create no new session (a resumed journal is left unchanged). Mid-turn failures print once on stdout (one `error:` line in text mode or one versioned `error` event in `--format json`), keep stderr empty, exit 1, and leave the prompt and failed model attempt in session history without inventing an assistant message.

Tracing diagnostics default to `error` for noninteractive commands, so warning/info tracing is hidden unless you pass `--log warn`/`--log debug` or set `DX_LOG`. Startup configuration, trust, instruction, and skill warnings are still printed directly to stderr as `dx: warning: ...`; the TUI also warns when the planning sandbox is unavailable. ANSI colors are enabled only when stderr is a terminal and `NO_COLOR` is unset/empty; redirected stderr is plain text. The full-screen TUI writes logs to `$XDG_STATE_HOME/dx/logs/dx.log` so they cannot overwrite the dashboard. Provider HTTP error bodies are logged at `warn` with the active bearer credential redacted, so the log keeps the full diagnostic detail; tokens, tool arguments, and prompts are not logged by default. Include `dx --version --verbose` and sanitized output when asking for help.

### Unanswered questions and swarms in headless runs

`dx run` has no interactive question handler. A turn that needs user input finishes with `input_required` and exit code 3. `/swarm`, prompts beginning with `/swarm`, and resuming an active swarm are refused before a session opens with exit 2 and guidance to use the terminal interface: `cannot run /swarm from dx run: swarm commands and active swarms need the terminal interface; finish an active swarm with \`/swarm finish\` there`. Ordinary children work headlessly.
