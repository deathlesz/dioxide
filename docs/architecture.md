# Architecture

[Usage](../README.md) · [Behavior](design.md) · [Configuration](configuration.md) · [Nix](nix.md) · [Developing](../AGENTS.md)

## Dependency direction

```text
dx (binary, CLI, wiring)
├── dx-tui        full-screen terminal frontend
├── dx-headless   noninteractive `dx run` frontend
├── dx-telegram   private Telegram bot frontend (`dx telegram`)
└── dx-acp        Agent Client Protocol stdio frontend (`dx acp`)
        │
        ▼
   dx-session     actor, tools, routing, auth/catalog, MCP, subagents, swarms
        │
        ├── dx-core       provider/tool contracts, agent loop, policy, events, compaction
        ├── provider crates (dx-openrouter, dx-opencode, dx-litellm, dx-chatgpt)
        ├── dx-openai     shared OpenAI-compatible wire/stream/retry layer
        ├── dx-http       shared HTTP/TLS/proxy/SSE
        ├── dx-tools      built-in tools
        ├── dx-mcp        MCP server lifecycle and tool adapter
        └── dx-sandbox    Bubblewrap sandbox and codemode isolation
```

There are no frontend dependencies in `dx-core` or `dx-session`, and core knows nothing about terminals, HTTP, or process management. Frontends never call providers or tools directly; they drive `dx-session` through a typed handle and consume ordered events. `dx` makes the four frontend crates optional through the default `tui`, `headless`, `telegram`, and `acp` Cargo features; a disabled frontend's dependency and subcommand are omitted while CLI-only commands still build.

## Crates

| Crate | Responsibility |
| --- | --- |
| `dx` | Clap CLI, startup/config/trust/auth wiring, `login`/`logout`/`doctor`/`models`/`sessions`/`config`/`usage`/`skills`/`trust`/`completions`, process entry, frontend selection. |
| `dx-core` | Provider-agnostic contracts: conversation, agent loop, policy gate, typed events, journal contract, context/compaction, prompt rendering, tool trait/registry, tasks/board/subagent/swarm/worktree interfaces, codemode protocol types. |
| `dx-session` | Shared application runtime: session actor, command/event boundary, journal persistence, config/trust/skills, route/auth/catalog, tool composition, MCP lifecycle, child runtime, swarms, worktrees, compaction/warming. |
| `dx-tui` | Terminal frontend: input loop, state/transcript projection, rendering, bridge to the session actor, questions, notifications, images/clipboard. |
| `dx-headless` | `dx run` frontend: prompt submission, ordered event pump, text/versioned JSONL output, signals and exit codes. |
| `dx-telegram` | Telegram long polling, private sender checks, delivery, interactive questions and per-user session adapters. |
| `dx-acp` | `dx acp` frontend over stdio: ACP v1/experimental v2 SDK router and handlers, session lifecycle, event/plan updates, form-elicitation question bridge, client MCP validation, stderr diagnostics. |
| `dx-tools` | Built-in tool implementations: files, edit, shell, managed processes, skills, recall, tasks, agent/swarm controls, questions, plans. |
| `dx-http` | Shared TLS roots, proxy policy, capped body reads, SSE framing. |
| `dx-openai` | OpenAI-compatible request serialization, SSE stream decoding, tool-call assembly, retry/replay guards, error mapping. |
| `dx-openrouter`, `dx-opencode`, `dx-litellm` | Chat-completions routes built on `dx-openai`; own endpoint paths, headers, catalog/billing quirks, auth. |
| `dx-chatgpt` | ChatGPT subscription inference over the Responses API; own request/response stream handling and subscription auth. |
| `dx-mcp` | Local stdio and remote Streamable HTTP MCP clients, admission/drain lifecycle, model-visible tool adapter. |
| `dx-sandbox` | Bubblewrap plan-mode command sandbox and empty-root codemode worker isolation with seccomp. |
| `dx-codemode-protocol`, `dx-codemode-worker` | Framed host/worker protocol and static QuickJS worker; the worker has no provider/tool access. |

## Control flow

1. `dx` parses the CLI and resolves project root, startup instructions, settings layers, trust, auth sources, and state paths.
2. Frontends call `dx_session::open(OpenOptions)`. It loads or creates the session journal, composes `Session`, starts the actor task, and returns a non-cloneable `SessionHandle` plus the single ordered `SessionEvents` receiver.
3. `SessionHandle` methods send typed `ActorCommand`s with oneshot acknowledgements. The actor owns mutable session state: queue/steering, turn scheduling, mode/model switches, discovery, MCP, subagents, swarms, and recovery.
4. A turn runs through `dx_core::agent::Agent::run`: build messages, call the selected provider over `Provider::stream`, apply the central `Policy` gate, dispatch tools, emit journal records/events, and compact context when needed.
5. `RoutingProvider` owns all configured route clients and routes each request by the canonical `route:model-id` pin. Missing credentials never fall back to another route.
6. Frontends receive events in publication order and read replaceable state through versioned watch snapshots.

## Events, state, and persistence

- `dx_core::event::AgentEvent` is the stable event model, including the versioned JSONL stream emitted by `dx run`.
- `dx_session::runtime::stream::SessionEvent` wraps agent events and session transitions with sequence/epoch identity for ordered frontend consumption.
- Watch snapshots (`SessionHandle::watch_*`) publish replaceable UI state: queue, processes, agents, tasks, context, reasoning, catalog, auth, limits, MCP. Snapshots are not event logs.
- One session owns its append-only JSONL journal under `$XDG_STATE_HOME/dx/sessions/<id>/`. The journal records messages, reasoning, model attempts, dispatch intent/results, usage, compaction, queue, members, tasks, and swarm state. Writes are ordered and have an explicit `sync()` barrier; there is no memory-only fallback.
- A journal has one writer lock. A torn final record can be repaired; corruption earlier in the journal prevents loading. Journals are not rotated automatically.
- Compaction uses two exclusive offsets into the immutable conversation: the projection replaces messages before `covered_messages` but the summarizer can read through the snapshot end. When the input does not fit, it checkpoints only the replaced prefix in bounded chunks. A full request rejected for context overflow can retry once with a shorter prefix. The local checkpoint path uses the selected model without tools, not a provider-native compaction endpoint. It records attempts and usage separately and journals a shrinking projection before publication. Background candidates belong to one agent, never hold wake barriers, and require an unchanged prefix and request settings before foreground adoption.
- The usage ledger under `$XDG_STATE_HOME/dx/usage/` is a rebuildable projection of session journals. Attachments and metrics live beside each session.
- Trust is bound to the project root and the SHA-256 of the project config bytes; changing the project config invalidates trust. `dx-session::onboarding` stores the owner-only first-run answer, and `dx-session::manage` provides validated read-only show/export and lock-checked delete/prune over session storage.

## Frontends

- **TUI** (`dx-tui`) owns terminal input, state, rendering, question routing, image/clipboard services, and local UI state (transcript scroll, expansion, composer draft). It translates input to `TuiCommand`, sends it through the bridge, and updates state from events/snapshots. `Esc` cancels; `Ctrl-C` also pauses members; rewind and fork are orchestrations over session commands.
- **Headless** (`dx-headless`) is the minimal noninteractive consumer. It opens the session with `IdleWake::CallerDriven` and no interactive question handler, pumps the ordered event stream to text or JSONL, maps outcomes to exit codes, and rejects `/swarm` and active-swarm resume.
- **ACP** (`dx-acp`) sits beside `dx-headless` as a `dx-session` consumer for editors. It owns stdio JSON-RPC transport and v1/v2 protocol mapping through the official SDK router, session lifecycle and event/plan translation, the form-elicitation `QuestionRouter` bridge, and client MCP validation/trust; it opens sessions with `IdleWake::CallerDriven`, refuses active-swarm and pending-input resume, shuts down all open sessions on EOF/connection close, and keeps execution policy in `dx-session`/`dx-core`.
- **Telegram** (`dx-telegram`) authenticates updates before routing to bounded per-user queues. Each worker drives one fresh session with automatic wakes and a question router; the ordered event reader and network delivery run separately. Interactive syntax, discovery readiness and foreground signals are shared through `dx-session`.
- A future frontend should sit beside `dx-headless` as a `dx-session` consumer, implement `QuestionRouter`, choose idle-wake/resume capabilities, and never move execution policy into the frontend.

## Providers and transport

- `dx-http` centralizes TLS, proxies, capped response bodies, and SSE parsing. `NO_PROXY` is honored; `network.proxy = "direct"` ignores proxy variables.
- `dx-openai` implements the shared OpenAI-compatible stack: request bodies, message/tool mapping, SSE decoding/assembly, retries (up to five attempts), replay guards, and redacted error conversion.
- Route crates add only route-specific endpoints, auth, attribution, catalog parsing, and wire/semantic differences.
- `dx-chatgpt` uses the Responses API directly over `dx-http`; it reuses retry/error helpers where compatible but has its own request/response adapter.
- Retry invariant: after a stream failure, a retry must reproduce already-delivered text/reasoning; once a tool call, finish reason, usage, or continuation state is delivered, dx does not replay the request. See [Behavior](design.md#d05--providers).
- `dx-core::route` and `dx-session::providers::Route` are the single route tables; aliases are only for typed input, never persisted.

## Tools, MCP, and codemode

- `Tool` (`dx-core/src/tool.rs`) defines schema, effect (`ReadOnly`, `Mutating`, `Process`, `Control`), availability, optional plan-mode denial, codemode overlap rules, and execution.
- `ToolRegistry` assembles built-ins, MCP tools, and conditional/session tools. `Policy::evaluate` runs before dispatch and is the single place enforcing mode, availability, and mutation restrictions.
- MCP (`dx-mcp`) supports local stdio and remote Streamable HTTP servers. `McpHub` starts servers, tracks generations/admission, stops/drains them, and adapts tools under `mcp__server__tool`. Lazy MCP hides schemas until `tool_search` exposes matching ones.
- Codemode splits policy from execution: `dx-core` brokers nested tool calls with per-call audit and concurrency rules; `dx-session` runs the static worker through Bubblewrap; `dx-codemode-worker` evaluates JavaScript in bounded QuickJS without tool/provider access. Cancellation/timeout never rolls back completed effects.

## Subagents, tasks, swarms, and worktrees

- `dx-core/src/subagent.rs` owns member identities, roles, limits, selection, registry state, and notice queues. Spawning is non-blocking; reports go through notices rather than interrupting a running turn.
- `dx-session` owns child construction/execution (`children.rs`, `spawner.rs`) and journals. Children inherit a restricted subset of parent tools and permissions and cannot widen them.
- Tasks (`dx-core/src/task.rs`) are dependency-tracked checklist items, not a scheduler. Task state is journaled separately from spawned agents.
- Swarms (`dx-core/src/swarm.rs`, `dx_session::swarm_hub`) share a board, budget, phase, and watchdog; `SwarmHub` is the sole writer of swarm records and board notices. The TUI manages live swarms; headless refuses them.
- Worktrees (`dx-core/src/worktree.rs`, `dx_session::worktrees`) never silently fall back to shared access. Standalone worktrees and new swarm integration branches start at committed `HEAD`, leaving staged, unstaged, untracked and ignored changes in the parent checkout. Landing refuses a dirty integration tree. In a swarm, `swarm_land` commits/rebase/fast-forwards an integration branch; outside it, worktrees are left for manual integration.

## Invariants and starting points

- Coding mode is autonomous; plan mode blocks mutation and sandboxes shell/codemode commands, failing closed if Bubblewrap cannot start. Project trust governs configuration authority, not sandboxing; `dx config show` and `dx doctor` report the active decision without prompting.
- Secrets stay out of logs, journals, and generated diagnostics; shells strip provider and configured MCP credential variables. Session exports intentionally contain transcript content (including prompts, tool output, and possibly secrets) and warn on stderr that they are sensitive; session reads/deletes reject path traversal, symlinked storage, and non-regular journals.
- Event publication is bounded and ordered; slow consumers apply backpressure rather than silently dropping events. Headless startup/preflight failures keep stdout empty with one stderr line and exit 2; mid-turn failures report once on stdout and exit 1.
- Journal dispatch intent precedes execution; outcomes are recorded after; interrupted/indeterminate work is never replayed automatically. Rewind appends a durable transition instead of deleting history.
- Start with `dx-session/src/runtime/handle.rs`, `runtime/actor.rs`, then `dx-core/src/agent.rs` and `compose.rs`. Read [design.md](design.md) for the behavioral contract.
