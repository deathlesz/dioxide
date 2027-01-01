# Agent Client Protocol (ACP)

[Usage](../README.md) · [Commands](commands.md) · [Configuration](configuration.md) · [Architecture](architecture.md) · [Behavior](design.md)

`dx acp` is dx's native [Agent Client Protocol](https://agentclientprotocol.com/) frontend for editors. It speaks ACP over stdin/stdout and drives ordinary dx sessions through `dx-session`; it is not a separate agent loop. Journals, configuration, project trust, tools, modes, MCP, and policy are the same as the TUI and `dx run`.

**stdout carries only ACP JSON-RPC.** Diagnostics and warnings, including deduplicated `dx: warning: ...` configuration/trust/session warnings, go to stderr so the editor's protocol stream stays valid.

## Starting

```bash
dx acp
```

Applicable flags:

| Flag | Effect |
| --- | --- |
| `--config <PATH>` | Explicit configuration layer, overriding project/user/system files for sessions. |
| `--log <LEVEL>` / `DX_LOG` | Diagnostics level (`error`, `warn`, `info`, `debug`, `trace`) written to stderr. |
| `--mode coding\|plan` | Initial mode for new sessions; overrides a resumed session's saved mode when given. |
| `--model <route:model-id>` | Initial model pin; overrides a resumed session's saved model when given. |
| `--trust-project` | Trust this project's configuration for this invocation only; not saved. |

`--resume` and `--continue` are not used with `dx acp`: the client chooses sessions over ACP (`session/new`, `session/load` in v1, `session/resume`, and `session/close`). Model layering and credential resolution follow normal dx startup and per-session configuration: CLI `--model`, `DX_MODEL`, `provider.model`, then the session's saved pin on resume; credentials come from environment variables or `dx login`/`auth.json`. There are no ACP authentication methods or login flow, so configure credentials before connecting. Missing models or selected-route credentials do not end the connection: the session opens, and a prompt fails or reports an error (no cross-route fallback). Configuration, instruction, and session-journal errors from `session/new`/`load`/`resume` surface as JSON-RPC errors.

## Protocol versions

dx uses the official Rust `agent-client-protocol` SDK and registers both ACP v1 and the SDK's experimental/unstable v2 handlers with its protocol router. The router selects v2 when the `initialize` request asks for protocol version 2 or higher, and v1 otherwise (including v1 requests and older fallback handling); initialization retry handling belongs to the SDK router. dx does not implement its own fallback loop. Most existing editors initialize at stable ACP v1.

### Session lifecycle

- `session/new` opens a fresh dx session for an absolute existing `cwd`; dx discovers the project root from it. The response carries the dx session id, plus modes (v1) and initial config options.
- `session/load` (v1) resumes a saved session and replays its history before responding. `session/resume` resumes a saved session without replaying history (v1); v2 `session/resume` replays when `replay_from` is `start` and otherwise resumes paused/idle. Other replay cursors are rejected.
- `session/list` lists saved dx sessions, optionally filtered by an absolute `cwd`. Pagination cursors are not supported.
- `session/close` closes an active session; closing an unknown id is a no-op. Closing the connection or EOF shuts down every open session: turns are cancelled, sessions are closed, journals are synced, and queued prompts are cancelled.
- `additionalDirectories`, `systemPrompt`, and initial `configOptions` are rejected on new/load/resume. A session belongs to its project root; resuming the same session while it is active in this connection or another process fails with a session/lock error.

### Prompts and updates

- Prompts accept text, images, and resource links. Text blocks are joined with blank lines; images are base64-decoded and attached to the session; resource links are rendered as readable text without fetching the URI. Image-only prompts get a placeholder text block. Audio, embedded resources, other unsupported blocks, empty prompts, and invalid image data are invalid params.
- Each image must fit `ui.max_image_encoded_bytes` before decoding. Per session, at most 64 prompts and 64 images may wait in the queue, with at most four times the per-image limit in total encoded image data and 64 MiB of text and metadata. Over-limit prompts are rejected without waiting for the active turn. A v2 retry with a known key uses the original prompt without charging the queue again. Up to 64 retries per session can wait for pending keys; additional pending retries are rejected immediately.
- If a prompt fails or is cancelled before submission, dx removes only its images from the pending draft and reports any cleanup failure. Accepted turns retain their attachments.
- v1 `session/prompt` responds when the turn finishes with an ACP stop reason (`end_turn`, `max_tokens`, `max_turn_requests`, `cancelled`), or with a JSON-RPC error on failure.
- v2 `session/prompt` accepts the prompt with a user message id; `idempotency_key` returns the same accepted message id for duplicates. Turn progress arrives through running/idle state updates, and the final idle state carries the stop reason or error. Prompts are serialized per session.
- `session/cancel` cancels the active turn and drained queued prompts; v1 completes with `cancelled`, while v2 reports the cancelled state/error.
- Updates cover user/assistant/thought chunks, tool calls and progress (read/edit/search/execute/think kinds, statuses, resolved locations), plan updates, current mode/config options, and v2 state updates. Displayed images come from stored files and respect the image size limit; oversized/unavailable images appear as omitted text.

### Modes and configuration

- Modes are `coding` and `plan`. Coding is autonomous without approval prompts; plan denies mutations and runs shell/codemode under the normal sandbox.
- v1 exposes `mode` alongside `model` and `reasoning_effort` in `configOptions` for clients such as Agentic.nvim. It also retains legacy `modes`, `session/set_mode`, and current-mode updates.
- v2 exposes `mode` as a config option alongside `model` and `reasoning_effort`; there is no separate v2 `set_mode` request.
- The model option appears only when the session has a selected model; there is no built-in default or model-less catalog fallback. Its values are canonical `route:model-id` pins from the catalog, including the current pin when the catalog omits it. Reasoning-effort options appear only once the session knows the model's supported levels. Updating an option returns the updated options and notifies config-option changes.
- ACP slash commands are not advertised (`available_commands` is empty in v2).

### Questions

- The `ask_user_question` tool uses ACP form elicitation only when the client advertised form elicitation capability at `initialize`.
- Each question becomes an indexed single-select or multi-select field (`q1`, `q2`, ...) plus an optional free-text custom field (`q1_custom`, ...); descriptions include option labels, descriptions, and previews.
- A client that does not advertise form elicitation, declines/cancels, disconnects, or returns malformed/incomplete content makes the question unavailable. The tool result is input-required: the tool call is reported failed with the reason, the turn ends (`end_turn`), and the next prompt continues the session.

### Plans

`present_plan` produces a plan update plus the normal tool call. In v1 the ACP `plan` update is sent only when the client advertised plan capability; its entries are pending, medium-priority lines derived from the plan Markdown. In v2 a Markdown `plan_update` is always sent. Presenting a plan does not switch modes or approve execution.

### Client-supplied MCP

- `mcpServers` on `session/new`, `load`, or `resume` accepts **stdio servers only**. HTTP, SSE, ACP, and custom/other transports are rejected with invalid params.
- Client-supplied MCP requires a **trusted project** (recorded trust, or `--trust-project` for this invocation). An untrusted project is rejected.
- Server names must be non-empty and unique, including against configured `[mcp.servers]`; commands must be absolute UTF-8 paths; arguments and env values may not contain NUL bytes; env names must be non-empty, unique, and contain neither `=` nor NUL bytes.
- The child runs at the project root with the client's literal env plus dx's standard `PATH`/`HOME`/`TMPDIR`, with no `pass_env` or broader environment inheritance. Provider credential variable names are rejected as env names. Env values are kept as secrets, never persisted or logged; all literal env names except the standard inherited `PATH`/`HOME`/`TMPDIR` are added to the session's shell `deny_env`.
- These servers are ephemeral (not written to configuration or state) and treated as mutating, so they are unavailable in plan mode. They must be supplied again to resume/load if desired.
- Configured dx MCP servers (`[mcp.servers]`, user config, trusted project config, `--config`) continue to work normally alongside them.

### Policy and client capabilities

Coding mode is autonomous: dx does not send ACP permission requests or use client filesystem/terminal capabilities, and tool execution stays in dx policy. Editor-side approval settings do not sandbox dx's shell or tools. Plan mode keeps dx's normal policy and Bubblewrap sandbox (failing closed if the sandbox is unavailable). A plan presentation neither changes mode nor authorizes execution.

## Editor setup

### Any ACP client

Point the client at `dx` with the argument `acp`, using stdio transport:

```text
command: dx
args: ["acp"]
transport: stdio
```

The client must speak ACP over stdio and supply an absolute existing `cwd` for `session/new`, `load`, and `resume`; dx resolves the project root from that directory. Add flags after `acp` if needed (for example `["acp", "--model", "openrouter:anthropic/claude-sonnet-4"]` or `["acp", "--trust-project"]`). Use an absolute `dx` path if the editor's `PATH` differs.

The editor plugin snippets below follow each plugin's upstream documentation at the time of writing; consult the plugin's ACP documentation if its configuration schema changes.

### Zed

In Zed, either use **Agent Settings → External Agents → Add Agent → Add Custom Agent**, or add this to Zed's settings (`~/.config/zed/settings.json` on Linux):

```json
{
  "agent_servers": {
    "dx": {
      "type": "custom",
      "command": "dx",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Start a dx thread from the Agent Panel or new-thread menu. Use `dev: open acp logs` to inspect protocol traffic. Zed may forward its configured MCP servers over ACP; dx rejects those unless the project is trusted. Record trust by accepting the prompt in the interactive TUI (verify with `dx trust list`), pass `--trust-project` in `args` (for example `["acp", "--trust-project"]`), or avoid forwarding MCP servers.

### Neovim

**agentic.nvim** (`carlos-algms/agentic.nvim`) supports custom ACP providers:

```lua
{
  "carlos-algms/agentic.nvim",
  opts = {
    acp_providers = {
      ["dx-acp"] = {
        name = "dx",
        command = "dx",
        args = { "acp" },
      },
    },
  },
}
```

**CodeCompanion** (`olimorris/codecompanion.nvim`) connects to custom ACP adapters. CodeCompanion implements ACP v1, so dx negotiates v1:

```lua
require("codecompanion").setup({
  adapters = {
    acp = {
      dx = function()
        local helpers = require("codecompanion.adapters.acp.helpers")
        return {
          name = "dx",
          formatted_name = "dx",
          type = "acp",
          roles = { llm = "assistant", user = "user" },
          commands = {
            default = { "dx", "acp" },
          },
          defaults = { mcpServers = {}, timeout = 20000 },
          parameters = {
            protocolVersion = 1,
            clientCapabilities = {
              fs = { readTextFile = true, writeTextFile = true },
            },
            clientInfo = {
              name = "CodeCompanion.nvim",
              version = "1.0.0",
            },
          },
          handlers = {
            lifecycle = {
              setup = function(self)
                return true
              end,
              auth = function(self)
                return true
              end,
            },
            request = {
              build_messages = helpers.build_messages,
            },
          },
        }
      end,
    },
  },
})
```

Start it with `:CodeCompanionChat adapter=dx`.

## Trust and secrets

- Project configuration is restricted unless trusted; restricted settings are ignored with stderr warnings. Trust is bound to the project root and the exact config bytes; editing the config invalidates recorded trust. `--trust-project` is invocation-only and never saved. `dx trust list` shows recorded trust and `dx trust revoke [path]` revokes it; the interactive TUI records trust when you accept the prompt.
- Client-supplied MCP requires a trusted project, including when `--trust-project` supplies the trust. Its env secrets are ephemeral, never logged or persisted, and rejected for provider credential names; their non-standard env names are withheld from shell commands through `deny_env`, while `PATH`, `HOME`, and `TMPDIR` remain inherited.
- dx credentials stay in environment variables, `dx login`, or owner-only `auth.json`; they are not exposed over ACP. `--trust-project` affects configuration authority, not dx's plan-mode sandbox.

## Troubleshooting

| Symptom | Check / fix |
| --- | --- |
| Client sees invalid JSON or no responses | stdout must contain only ACP JSON-RPC; ensure wrapper scripts do not print there. Run `dx acp --log debug` for diagnostics (stderr) and check the client's ACP log (Zed: `dev: open acp logs`). |
| Protocol/version mismatch | Check the client's ACP log for the negotiated version. v2 is selected only for an initialize requesting version 2+; v1 clients negotiate v1. |
| Model or credential errors | ACP has no login flow and no built-in default model; the model option is absent until a model is selected. Pass `--model` or set `provider.model`/`DX_MODEL`, and configure the route credential with `dx login` or the route env var, then retry. |
| Session creation rejects MCP servers | Client-supplied MCP is stdio-only and needs a trusted project. Either trust the project (`--trust-project` or recorded trust), remove forwarded MCP servers, or define them in dx config instead. |
| Questions report unavailable / input required | The client must advertise form elicitation. Other clients get an input-required end turn with the reason; continue with a new prompt. |
| Resume fails or is locked | Use the client's session list/resume (v1 `session/load` or `session/resume`; v2 `session/resume`, optionally with `replay_from: start`). `--resume`/`--continue` do not apply. A session active in another process holds its journal lock, and a session belongs to its project root. |
| Plan updates missing | In v1 the client must advertise plan capability; v2 always receives plan updates. The `present_plan` tool call is still reported either way. |
| Session request rejected for unsupported fields | Remove `additionalDirectories`, `systemPrompt`, and initial `configOptions`. |
