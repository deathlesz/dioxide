# dx Design

Authoritative behavior specification for dx 0.1.0. Terse by intent: each bullet is a contract that tests and reviews hold the code to.

- User guide: [README.md](../README.md)
- Nix modules: [nix-modules.md](nix-modules.md)
- Repository conventions: [AGENTS.md](../AGENTS.md)

D01–D03 scope and architecture · D04–D07 interfaces, providers, tools, autonomy · D08–D10 plan mode and MCP · D11–D14 persistence and delegation · D15–D16 quality and guarantees.

---

## D01 — Scope

- A full-screen TUI and a headless CLI in one Rust workspace. Linux-first; core traits stay portable, Linux sandbox code stays behind a platform boundary.
- Providers: OpenRouter, OpenCode Go, Google Gemini, ChatGPT subscriptions, behind one interface with a merged catalog (D05).
- No plugin system. Tools integrate over MCP; skills are instructions and files, never loaded code.
- Responsiveness beats closure size. Measure before optimizing.

---

## D02 — Project root and configuration

**Root.** Inside Git, the root is the worktree root; otherwise the launch directory. Broken Git invocations are errors. Launch directory and root are canonicalized, the launch directory must be inside the root, and `/` or a `core.worktree` redirect without the launch directory is refused. Shell commands start in the launch directory. The root supplies `.dx/config.toml`, `.dx/skills`, agent profiles, and `AGENTS.md`. Only the root `AGENTS.md` is loaded, and only if its canonical target is a regular file inside the root (an escaping or non-regular target is ignored with a warning).

**Layers (TOML, highest first):** CLI flags, environment (`DX_MODEL`, `DX_MODE`, `DX_BASE_URL`, provider keys, …), `--config`, project `.dx/config.toml`, user `$XDG_CONFIG_HOME/dx/config.toml`, system `/etc/xdg/dx/config.toml`, defaults. Implicit XDG roots must be absolute; an empty or relative `XDG_CONFIG_HOME`/`XDG_STATE_HOME` falls back to `.config`/`.local/state` under an absolute `HOME`. No valid config base skips user config and skills; no valid state base fails startup. `XDG_CONFIG_DIRS` keeps absolute entries only, defaulting to `/etc/xdg`.

**Authority-granting settings:** `provider.base_url`, `provider.model`, `skills.paths`, `ui.notify_command`, `[mcp.servers.*]`, `[warming]` (any field that enables or configures it), and `agent.mode = "coding"` may come only from user config, environment, `--config`, CLI flags, or a **trusted project**. System config can never grant them. An untrusted project can at most tighten to `plan`; a restricted key it sets is ignored with a warning naming the setting, file, and remedy, never the value. A model pin picks the paying credential, so it is restricted like the endpoint; warming spends money in the background with nobody typing, so it is restricted the same way. `FileConfig::requires_trust` is the single predicate, and the restriction pass destructures `FileConfig` exhaustively so new fields must be classified.

**Additive-deny.** An untrusted or system layer may lower, never raise, `agents.max_concurrent`, `agents.max_spawns_per_turn`, `agents.wake_on_finish`, `swarm.budget_usd`, `agent.max_output_tokens`, `agent.reasoning_effort`, and `shell.max_output_bytes` relative to the layers below (an unset output budget means a share of the context window, so it can only lower a budget a lower layer named). Such layers may only append to `tools.disabled` and `shell.deny_env`. Other project fields cannot widen tools, redirect credentials, or leave plan mode.

**Trust store.** `$XDG_STATE_HOME/dx/trust.json`, owner-only, keyed by canonical root and bound to the SHA-256 of the project config. Updates hold an exclusive `trust.lock` from read through atomic publish; readers see complete documents.

- One project-config snapshot per startup feeds the trust check, the prompt, and final settings. Edits invalidate the hash at the next startup.
- Trust never extends by prefix or to subdirectories; symlinks sharing a canonical root share a decision.
- The TUI prompts only when restricted keys are requested: trust and remember, continue without the project layer, or exit.
- `dx run` never prompts: it warns and applies the restricted layer. `--trust-project` trusts one run without persisting.
- `dx trust list|revoke` manage decisions; revocation affects future checks only.

**Removed:** `[approval]` warns as unknown, `DX_APPROVAL_MODE` is ignored, `--allow-dangerous`/`--autonomous` are rejected.

---

## D03 — Workspace

| Crate | Responsibility |
| --- | --- |
| `dx-core` | Conversation/tool types, provider and tool traits, policy gate, agent loop, context budgeting, task graph, subagents (member runtime), swarm board and budget, worktree interface, typed events. |
| `dx-http` | HTTP/TLS client builders, `HttpStream`, capped body reads, SSE decoder. |
| `dx-openai` | Chat Completions serialization, stream assembly, shared route plumbing, error classification (OpenRouter, OpenCode Go). |
| `dx-chatgpt` | ChatGPT Responses adapter and subscription catalog. |
| `dx-google` | Gemini `generateContent` adapter. |
| `dx-openrouter` / `dx-opencode` | Catalog, headers, and reasoning request shape per route. |
| `dx-tools` | File, edit, patch, shell, process, recall, task, subagent, board, and landing tools. |
| `dx-mcp` | MCP lifecycle over `rmcp`, transports, plan-mode trust. `mcp__server__tool` naming lives in `dx-core`. |
| `dx-sandbox` | Bubblewrap planning sandbox. |
| `dx-tui` | Dashboard, renderer, board drawer, editor, clipboard, terminal lifecycle. |
| `dx` | CLI, config/trust, skills, sessions/usage, swarm hub, headless renderer, composition. |

`dx-core` consumes normalized requests and emits typed `AgentEvent`s (text, reasoning, tools, questions, tasks, processes, usage, completion, errors). That stream is the public schema: headless JSONL writes it and journals record what it describes. Frontend-only state (session on screen, queues, tray, selections, process display) travels on the TUI-only `UiControl` bus; it has no serialization and no agent-loop producer. The forwarder merges both into one ordered stream by stamping control messages with the agent-event position. Provider and tool crates never depend on `dx-tui`. Permissions are enforced centrally before dispatch.

---

## D04 — Interfaces

### Dashboard

- **Layout:** transcript and sidebar from the top edge; transcript text at column 5; one blank row between entries. Notices, follow-ups, attachments, panels, and completions sit between transcript and composer.
- **Composer:** raised block with a mode-colored edge (Plan amber, Coding blue), up to six editor rows, and an identity row `mode · model · provider · effort` (default effort omitted; narrow widths drop effort, then provider, then shorten the model).
- **Sidebar:** at ≥110×20, 30 columns showing title, context (tokens, utilization, nonzero spend), and tasks. `/sidebar` toggles per session. One fixed dark palette; there is no `ui.theme`.
- **Startup:** the first frame renders before catalog discovery and MCP startup finish. Both run in parallel with deadlines; prompts and notice wakes queue until both settle, so the first request never sees partial limits or tools. A catalog failure falls back to configured limits; a failed MCP server logs one warning. Headless runs await startup inline.
- **Banner:** two rows (`█ dx v<version>` and `Breathe out code.`) on new sessions only, never on resume.
- **Terminal lifecycle:** always restore state (including mouse capture) on exit, error, cancel, or an interface-thread panic. Other-thread panics go to the diagnostics log. The UI exits non-zero with a visible error if the driver task or event stream disappears.
- **Diagnostics:** nothing writes stderr while the TUI owns the terminal. `--log`/`DX_LOG` writes `$XDG_STATE_HOME/dx/logs/dx.log` (private, created on first record).

### Rendering

- Streaming never blocks input or redraws. Wrapped lines are cached by entry revision, live-block generation, and width; idle CPU stays near zero. Live markdown renders block by block; an unterminated code fence renders unhighlighted.
- Reasoning shows `Thinking`, then `Thought` with elapsed time (display-only, never journaled). Toggling hides only its body.
- Most tools render as one status row. User prompts, shell and file mutations, plans, and agent cards are raised blocks with a `┃` ruler. Shell output keeps its last ten wrapped rows and mutations eight; `Ctrl-O` expands. Failures never collapse. Omitted rows and capture truncation are marked separately.
- A finished live turn shows mode, model, elapsed time, and tokens/s when known. It is not restored from the journal.
- `PgUp`/`PgDn` scroll a viewport; new lines don't shift a scrolled-up view; **Jump to latest ↓** and `/latest` reattach.
- Dragging selects transcript cells and copies on release (`wl-copy`, `xclip`, then OSC 52, preferred over SSH). Copies are async with a deadline. `[ui] mouse = false` disables capture.
- **`↓` drawer.** A `↓` on a one-line composer that history recall did not take and no completion covers opens the view for the state on screen: the swarm board while a swarm is live or done, otherwise the activity menu once any agent or process exists. With nothing to show the editor keeps the key. `/agents` and `/activity` open the same view; `/process` is unchanged.
- **Board drawer.** It sits under the composer, between the composer and the footer, in the dx palette on the raised background; on a short terminal the drawer is clipped before the composer or the footer is. Header `swarm <name> · live|done|finished · <N> posts · $<spent> / $<budget>`. Roster: coordinator, then swarm members grouped working / sleeping (queued included) / paused / failed / removed, then plain subagents, then processes; each row carries status, elapsed time, model, and latest post. Feed: `#N @from → @to · hh:mm:ss · first line`. Detail pane: the selected post as markdown. `j/k`/`↑`/`↓` move, `Tab`/`Shift-Tab` switch panes, `g`/`G` first and last, `f` follows, `p` filters (`Esc` clears the filter before it closes), `Enter` opens a member or toggles the detail, `s` confirms a process stop, and `q` closes. A finished swarm's board opens as read-only history.
- **Member view.** Opening a member swaps the transcript for that member's live conversation, rebuilt from its own journal and then streamed, under the banner `viewing @name · <state> · <elapsed> · esc back`. It is a transcript of its own — same rendering, images, reasoning, live tool cards, paging, wheel scrolling, `Jump to latest ↓`, selection and copying as the session's — so opening it leaves the session transcript's position and layout cache intact, and `Esc` returns to them. A call the member's journal dispatched and has not answered is drawn as running while the member works and as interrupted once it is not; the result that arrives later completes that row instead of adding a second card. The composer is prefilled with `@name `.
- **Swarm card and status rows.** `/swarm` draws `▸ swarm <name>` with a bounded task in place of the user's own line; the model receives the whole task. While a swarm is live or done, one row above the composer reads `swarm <name> · #<latest> <author>: <first line> · <N> posts · ↓ board`, followed by one row per working member (`@name · <elapsed> · <steps> steps · <current tool or thinking>`), with elapsed and steps recomputed on every frame and a frame drawn at least once a second while a member works, so a member that works between publishes still reads as alive. A rejected command keeps a row beneath them.

### Plans, mode switches, side questions, handoff

- A presented plan is a never-collapsed amber block. A live `present_plan` ending a plan turn opens a hand-off panel: **Implement here** (switch to coding, submit `Implement the plan you presented.`), **Implement in a new session** (seeded with the plan), or **Stay in plan mode**. It never blocks a turn, is dismissed by typing, and never shows on resume.
- User-initiated mode switches draw a `plan → coding` divider; startup and resume draw none.
- `/btw <question>` streams into a panel above the composer, idle or mid-turn (mid-turn it carries what the turn last sent). It carries no tools, is never journaled or restored, and the next real request never contains it. `Esc` cancels it before cancelling a turn. One panel at a time; session switch or quit cancels it, recording any observed usage.
- `/handoff` runs one turn asking for a brief, then starts a new same-mode session seeded with that reply. It is refused mid-turn or without a model. Only a non-blank final assistant reply without tool calls qualifies; otherwise it warns and starts nothing. Old messages do not travel.

### Input

- **Prompt history:** `↑`/`↓` on a single-line composer with no popup walk this session's prompts, then the project's recent sessions (scanned at startup). Notice envelopes and skill wrappers are excluded; repeats appear once; the draft is restored at the end.
- **Commands:** one table backs `/help` and completion (first-token filter, 6 rows, arrows/`Tab`/`Enter`/`Esc`). `?` on an empty composer opens the searchable palette. `Tab` toggles mode when nothing else holds focus. `Alt-E` or `/reasoning` opens the effort picker. `/process [list|view|stop] [id]` manages managed processes. `/agents` and `/activity` open the `↓` view. `/swarm [--budget <usd>] <task>` starts a swarm, and `/swarm board`, `/swarm budget <usd>`, `/swarm finish`, `/swarm status` drive it: one swarm per session, a second start is refused until the first is finished, a start is refused mid-turn and without a model, and the budget cannot be set below what the swarm already spent. `/login` and `/logout` follow D05.
- **Member addressing:** a prompt beginning `@<name>`, `@<group>`, or (while a swarm is live) `@all` is a message to those members, not a prompt. With a live swarm it is mirrored on the board as a post from `@user`, and an address the board does not know is delivered to that child directly; otherwise it wakes the member directly. A token that is not member-shaped (`@src/main.rs`) stays a file mention and an ordinary prompt, once agents or a swarm exist, a member-shaped token matching nobody is refused with `no agent named @x` and never reaches the model, and an address with no text sends nothing.
- **`@` mentions:** completed from a background gitignore-aware index; they stay plain text and never auto-read files.
- **Reasoning levels:** `default`, `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, offered per the model's catalog; switching models clamps the level.
- **Interrupting:** `Esc` while busy cancels the coordinator's own turn and leaves every member working; a one-line notice names how many members (or plain children) are still working and that `Ctrl-C` stops them with it, or that `/swarm finish` ends the swarm. `Ctrl-C` while busy cancels the turn and pauses every working member. `Ctrl-C` when idle quits. When session writes are blocked, either interrupt pauses the members too: nothing that happens to them could be recorded.
- **Steering and follow-ups:** `Ctrl-Q` queues. Steering delivers at safe boundaries (after a text-only reply or after all tool calls of the current message) without cancelling in-flight calls; only cancel or mode switch interrupts a batch. `Alt-Up` retracts: after the driver durably clears the queue it acknowledges exactly what it took (steering first, then FIFO follow-ups) and the composer prepends it. A queued message is consumed by its own user-message journal record. Cancelled, failed, or resumed turns hold the queue until `Alt-Up`; successful turns drain it.
- **Questions:** an inline panel in the composer slot: numbered rows, a `Type something.` row, tabs plus a `Review` tab for two or more questions, `multiSelect` checkboxes, direct `1`–`4` keys, and markdown previews split only at ≥100 columns. Answers route through the question router exactly once.
- **Editor:** one Emacs-style editor for composer, filters, and custom answers (`Ctrl-A/E/B/F/P/N/K/U/W/Y/D/H`, `Alt-B/F`). `Ctrl-D` quits only on an empty composer.
- **Footer:** one row: launch path and branch (or `esc interrupt` mid-turn), then input/output totals, cache rate, context usage, cost, and `? commands`. A total or cost ending in `+` is partial: the shown part is exact. Narrow widths drop hint, cost, cache rate, then totals; below 40 columns only context remains. Unknown limits omit the percentage.
- **Busy line:** spinner, verb, elapsed time, as the last live row. Verbs rotate every 20 s, seeded by session and turn.
- **Notifications:** a bell plus one fire-and-forget desktop notification (`notify-send` or `[ui] notify_command` from user/`--config` only) with one of four fixed labels: `Turn finished`, `Turn failed.`, `Plan is ready.`, `Question waiting.`. At most one per turn; no error text is sent. `[ui] notifications = false` disables both.
- **Provider failures:** recognized quota, credit, or policy failures show as one route-labeled error with a static next step; retry, routing, headless events, and journals are unchanged.

### System prompt

Sections, blank-line separated, volatile last: preamble (tool list and editing rules) → `<addendum>` (`agent.system_prompt_extra`) → `<skills>` index → `<project_context>` (root `AGENTS.md`) → `<cwd>` → `<environment>` → `<plan_mode>` → `<mode_change>` (first request after a user switch only). The preamble directs `read_file` to inspect, `edit_file` for atomic exact replacements, `apply_patch` for multi-hunk or multi-file edits, `write_file` for new files, and never `sed -i`, one-liner scripts, or shell redirection.

- **`<conditional_tools>`.** After the mode prompt, a request that offers a tool whose availability is conditional carries `<conditional_tools>` with `These tools are available right now:` and one `` - `name`: guidance `` line per such tool in name order; the guidance is the static table's line, falling back to the tool description's first sentence. The section is absent — the prompt byte-identical to the mode prompt — when no conditional tool is offered. `<tools>` lists only statically available tools, so the prompt names exactly what the request offers.
- **Availability rule.** A tool declares `Always`, `Offered`, or `Unavailable(reason)` against live state, evaluated at each request boundary. A call to a tool that is not offered is refused by the policy gate with `` `<tool>` is not available now (<reason>) `` before the tool body runs, journaled as a denial and never executed. `[tools] disabled` still removes a tool outright, conditional names included. The list changes only on real state transitions (first managed process, first member, swarm start or finish), because a changing tool list costs prompt-cache hits.

### Images

- Attach regular files (FIFOs, devices, directories refused before reading) or Linux clipboard images (PNG, JPEG, WebP, GIF) up to `ui.max_image_encoded_bytes` (20 MiB default), copied into session storage. A tray shows pending items; they move into the transcript on journal confirmation.
- Protocol: Kitty, Sixel, or iTerm2 (auto-detected; under tmux only with `TERM`/`TERM_PROGRAM` indicating it), else halfblocks; `DX_IMAGE_PROTOCOL` overrides. Decoding is lazy on ≤2 workers with 64 MiB decoded and cache caps; bad files keep their caption with a preview-unavailable line. Resume never requeues submitted images.
- `read_file` on an image returns the picture: magic bytes decide, the file goes through the attachment validation path, and the result carries a caption (`shot.png · image/png · 1200x800 · 34 KiB`). Other binaries keep the not-UTF-8 error.
- Tool messages are text on the wire, so images are emitted as one `user` message of `image_url` parts after the whole tool-result batch, never interleaved with `role: "tool"` messages.

### Headless

`dx run` writes streamed text or versioned JSONL (public agent events only) to stdout, diagnostics elsewhere. An unanswered question exits nonzero with `input_required`. Headless runs never wait for approval.

A prompt that is `/swarm [--budget <usd>] <task>` (or its `start` alias) opens a swarm and the run keeps taking coordinator turns: it ends when the coordinator posts `done: true`, when the swarm is quiet after the watchdog's one chase, when the budget is exhausted (exit 4), on an unanswered question (exit 3), or when it is interrupted (exit 130). Members it leaves working are paused, never retired: finishing a swarm stays the user's `/swarm finish`, so a resume finds a swarm it can still steer, answer, and finish. Its last JSONL line is `run_finished`, carrying `stop_reason` and the swarm's name, phase, budget and spend. Every other `/swarm` subcommand is a usage error (exit 2). A plain prompt still takes exactly one turn and writes no swarm event.

- **Swarm events.** Member lifecycle, board posts, and swarm lifecycle are public agent events and appear in JSONL; text mode renders them as one bracketed line each (`[board #3 coordinator → verifier, all: first line]`, `[swarm auth-fix started, budget $5]`, `[swarm auth-fix finished, spent $1.20, integration dx/s1/swarm-auth-fix]`).

---

## D05 — Providers

- **Merged catalog.** Order: OpenRouter, OpenCode Go, ChatGPT, Google. Duplicate IDs stay separate rows; labels are `ChatGPT (subscription)` and `Google Gemini`. A route is discovered only with a credential. Failed discovery warns without replacing that route's snapshot; a successful empty result removes its rows. A usable snapshot for the pinned route lets inference start without waiting for discovery. The private, size-bounded cache is scoped by endpoint (and sign-in grant for ChatGPT) and is advisory only.
- **Billing pins.** Selection requires `route:model-id` (`openrouter`, `opencode-go`, `chatgpt`, `google`). Only the exact route and ID supply catalog metadata. For an unlisted pin the adapter reads that one model by exact ID when it can (Google `GET /models/{id}`), else the pin uses local limit fallbacks. A headless run with no usable cached row waits for this; a warm run starts from cache and refreshes without applying the result. A failed read changes nothing and never adopts another route's row. Resume requires a valid saved pin. Catalog refresh, logout, and failures cannot change billing. Compaction, side questions, and inherited children use the selected route; a child pinned to a model bills that pin's route (refused if it has no credential, never rerouted).
- **ChatGPT.** Fixed `https://api.openai.com/v1`, no redirects or generation retries. The authenticated account catalog supplies visible slugs, context windows, input modalities, and reasoning levels (none advertised → `default` only). Requests stream local history with `store: false`, send `prompt_cache_key` derived from the conversation's `session_id` (omitted on one-off compaction requests), and group local functions in the `dx` namespace. The output cap budgets locally only (the route publishes none). Only terminal success dispatches function calls. Usage reads both `cached_tokens` and `cache_write_tokens` from `input_tokens_details` and has no imputed API cost.
- **Google Gemini.** Fixed `https://generativelanguage.googleapis.com/v1beta`, no configurable endpoint, redirects, or generation retries; the key travels only in `x-goog-api-key`. Discovery is the paginated `GET /models` filtered to `generateContent`. Requests are `generateContent`/`streamGenerateContent?alt=sse` bodies built from the JSON Schema tools; `systemInstruction`, `tools`, and `generationConfig` serialize deterministically for implicit caching. Capability rows are provisional local evidence (derived from OpenCode and Pi implementations, not official documentation): thinking controls (`thinkingLevel` or `thinkingBudget` per exact ID), call IDs, and signature replay. An unlisted ID is `UNKNOWN` (no image or reasoning claim, `default` only), never inferred from its family; `xhigh`/`max` are offered nowhere. Thought text is never stored. No retry or fallback: failures are reported on this route and never sent elsewhere.
- **OpenRouter.** `https://openrouter.ai/api/v1`, overridable by `provider.base_url`/`DX_BASE_URL` under trust rules. Requests carry `User-Agent: dx/<version>`, `HTTP-Referer: https://github.com/deathlesz/dioxide`, `X-OpenRouter-Title: dx`, and `X-OpenRouter-Categories: cli-agent`. These make dx publicly visible in OpenRouter rankings; `X-OpenRouter-App-Visibility: hidden` opts out. Requests send top-level `session_id` (capped to 256 bytes) for provider sticky routing and session affinity. On normal session traffic (`CachePolicy::Default`), Anthropic Claude models send top-level `cache_control: {type: "ephemeral"}` (5-minute advancing breakpoint) and Alibaba explicit-cache models (an exact-slug allowlist: `deepseek/deepseek-v3.2`, `qwen/qwen3-max`, `qwen/qwen-plus`, `qwen/qwen3.6-plus`, `qwen/qwen3-coder-plus`, `qwen/qwen3-coder-flash`, matched after any `:variant` suffix is stripped and dated snapshots excluded) attach `cache_control: {type: "ephemeral"}` to the trailing user/system text block; one-off compaction requests (`CachePolicy::Disable`) omit `cache_control`. Usage reads both `cached_tokens` and `cache_write_tokens` from `prompt_tokens_details`.
- **OpenCode Go.** Catalog `GET https://opencode.ai/inference/go/v1/models` (discovered only with a key) and chat `POST …/go/openai/v1/chat/completions`. The base URL is fixed. Every chat request sends `User-Agent: dx/<version>` and `x-opencode-session: ses_<conversation-id>`; Go requires it and uses it for prompt-cache routing, so it is stable for a conversation and restored on resume. A child is its own conversation (`<parent session>-<child id>`). Abuse monitoring is OpenCode's, not dx's.
- **Session warming.** Opt-in (`[warming]`, disabled by default; gated by project trust because it incurs background API spend). Interactive top-level TUI sessions only — never headless runs or subagents. After a normal model turn, sends periodic keep-alive requests every `interval` (default `4m`) up to `duration` (default `30m`) using the exact current prompt prefix plus a transient keep-alive prompt, without mutating conversation history or dispatching tools. Records `ModelAttempt` and `UsageRecord` (`kind: "warming"`), cancels immediately on user input, resets on session/model/mode/reasoning/credential changes, and stops for the session if a warming call misses the cache (`cache_read == 0` or `cache_read < cache_write`).
- **Credentials.** Environment keys beat saved ones: `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `GOOGLE_API_KEY` then `GEMINI_API_KEY`. Saving never overrides an environment key; logout removes only the saved entry. TUI and CLI share one store: `dx login <route>` takes masked entry, or one line of stdin without a terminal (trailing newline dropped, empty or over-long refused), so keys never touch argv or echo. ChatGPT sign-in validates OAuth state, PKCE, and signed identity before storing a grant in owner-only version-1 `auth.json`. Refresh is bounded and serialized across processes; rotation is saved atomically and an in-flight rotation completes (the CLI drains it with a bounded wait). Logout waits for the lock without blocking the UI and reports a busy file instead of hanging. One registration per state directory; logout is local only. OAuth display and paste stay out of journals and transcripts. Runs and `dx models` never start sign-in.
- **Shared plumbing.** `dx-http` owns HTTP/TLS and SSE; `dx-openai` owns cancellation, retry, and Chat Completions; `dx-chatgpt` owns the Responses dialect.
- **Models.** Headless runs require a configured or saved pin. The TUI defaults to `openrouter:deepseek/deepseek-v4.1-flash-1017`. `/model` switches at turn boundaries.
- **Streaming.** Reassembles text and fragmented tool-call IDs, names, and JSON arguments, and validates calls before dispatch. Without an index, a fragment is attributed only when unambiguous: a known id continues its call, a new id opens the next, a blank id continues the sole open call; anything that could extend more than one call fails the stream. A split id counts as separate calls and is refused. Errors are mapped clearly (auth, rate limit, payment, transport, unsupported model, malformed stream). Executed tools are never auto-replayed after cancel or failure. A text-only reply of fabricated tool markup (`<tool_result>`, `<tool_call>`, `<function_call>`) is shown with a warning, never treated as a result.
- **`Retry-After`.** A rejected request (429, or 402 only for `openrouter_in_flight_budget`) with delta-seconds `Retry-After` ≤120 s is re-sent, at most 5 attempts, each announced by one warning. Nothing was billed or dispatched, and dropping the stream drops the wait. Refusals waiting cannot clear (`openrouter_credits`, `openrouter_key_limit`, unknown source, absent or over-cap header) report the provider's `limit_source`. A mid-stream failure is never retried.
- **Reasoning effort.** OpenRouter: `default` omits the field, `off` sends `reasoning: {enabled: false}`, levels send `reasoning: {effort}`. Go: `default`/`off` omit it, levels send `reasoning_effort`. ChatGPT: `default` omits, `off` sends `effort: "none"`, levels send `effort`. Google: `default` omits `thinkingConfig`; exact IDs evidence `thinkingLevel` or `thinkingBudget` (`off` is budget zero only where recorded); an override the row does not accept is refused before sending. Catalog metadata decides support; switching to a model without reasoning resets to `default` with a warning.

---

## D06 — Tools and processes

| Tool | Behavior |
| --- | --- |
| `read_file` | Bounded reads; reports missing paths and truncation, and line totals as lower bounds (`at least N lines`) past its scan budget. Images per D04. |
| `write_file` | Create or deliberately overwrite files, inside or outside the root. |
| `edit_file` | Atomic multi-block exact replacement against the original; refuses non-regular files and files over 8 MiB before reading; fails unchanged on missing, ambiguous, or overlapping matches. |
| `apply_patch` | Validated unified patches under the same guards; reports conflicts, never silently overwrites. |
| `bash` and processes | Fresh Bash per command, bounded output, background handoff, `process_wait`, `process_output`, `process_stop`. |
| `task_*`, `spawn_agents`, `agent_steer`, `agent_remove`, `agent_update`, `agent_wait`, `agent_status` | D13. A member is addressed by id, name, or group (`agent_steer` and `agent_update` refuse a group of several); a report arrives at the end of every turn. |
| `board_post`, `board_read` | D13. One journaled board per swarm; a post wakes only the members it addresses, with the posts they have not read. Because every addressee pays for a turn, the coordinator and member prompts tell the model to address only who must act: members report to `@coordinator`, never `@all`, and the coordinator's `done: true` goes to `@user`. |
| `swarm_land` | D14. Commits the caller's worktree, rebases it onto the swarm's integration branch, and fast-forwards that branch. |
| `recall` | Read-only search across prior sessions (D11). |

There is no file-search or web tool; use `rg` via `bash`, or MCP.

- **Conditional availability.** Each request offers only the tools whose condition holds: `board_post` and `board_read` while a swarm is active and the caller is the coordinator or a member; `swarm_land` for a swarm member with a worktree of its own, while the swarm is active; `agent_steer`, `agent_remove`, `agent_update`, `agent_wait`, and `agent_status` while the session has at least one member that is not removed (root only); `process_output`, `process_wait`, and `process_stop` while a managed process exists. `spawn_agents` and every other tool stay statically available. A call to a tool that is not currently offered is denied by the gate (D04), never run.
- **Shell.** Each command runs in a fresh Bash with the launch cwd and filtered environment (D07); `cd` and `export` don't persist. Inherited variables pass as bytes. Truncation is always reported.
- **Background processes** stream live output to their card at ≤20 updates/s (display-only: never journaled, never in model context, never waking the agent). A self-exit injects one root notice (ID, command, state, exit code/signal, elapsed, bytes, truncation flag, last 2 KiB, pointer to `process_output`). With `[shell] notify_on_exit = true` (default) it wakes an idle agent; otherwise it delivers before the next prompt.
- **`process_wait`** blocks for whole seconds (default 120; `0` none; max 1 day) and returns state plus the last 2 KiB. An exit seen by a wait consumes its notice; a timed-out wait claims nothing.
- `process_stop`, `/process stop`, and shutdown produce no notice. On exit dx terminates and reaps managed process groups; `setsid` descendants can survive, and coding mode makes no PID-namespace or cgroup claim.
- **Disabling.** `[tools] disabled` removes tools from the registry, prompt, and child registries. Names are validated at startup (typos are errors; conditional names are accepted); `mcp__*` names match dynamically (an unmatched one warns). A role naming a disabled tool warns.

---

## D07 — Autonomy and credentials

- **Coding mode is autonomous.** Writes anywhere, destructive commands, and package changes run with the user's privileges and no sandbox, approval, classifier, or grant. The user controls the blast radius through mode, launch environment, and project.
- **Plan mode is the boundary.** It denies mutating effects and sandboxes shell commands (D08). Nothing (model, instructions, skills, subagents, config, MCP) can disable it. Direct reads are unrestricted in both modes.
- **Credentials.** `auth.json` is the only non-env key store; it never becomes a Nix build input or enters logs, journals, transcripts, or shell environments. Shells strip `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `GOOGLE_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, and every configured MCP credential variable; the provider variables are also refused as MCP `pass_env`. In coding mode MCP servers get only their own variables; in plan mode local servers get none. Env filtering reduces accidents and is not a boundary.
- **Shared workspaces:** concurrent agents can overwrite each other's files and shell state.

---

## D08 — Plan mode

Plan mode is for exploration, questions, and presenting a plan. File tools, shells, and local MCP servers cannot write project or host files; saving a plan needs coding mode. The only host exceptions are session/usage storage, provider requests, and trusted remote MCP servers.

- The current request's `<plan_mode>` block governs; earlier environment blocks are history. `present_plan` proposes and neither switches modes nor authorizes implementation.
- **Sandbox ("read the whole host, write nothing"):**
  - `/` and every nested submount are bound read-only individually. Only a private disposable `/tmp` and `/var/tmp` are writable; read-scope roots are re-bound read-only so projects under `/tmp` stay readable.
  - The environment is reduced to `PATH`, `HOME`, `LANG`, `LC_*`, `TZ` plus non-denied extras, passed via `execve` (never `--setenv`, keeping values out of `/proc/<pid>/cmdline`). `SSH_AUTH_SOCK`, `DBUS_SESSION_BUS_ADDRESS`, `WAYLAND_DISPLAY`, `DISPLAY`, `NIX_REMOTE`, and the provider key variables are always dropped.
  - The network namespace is unshared and seccomp denies `socket`, `socketpair`, `connect`, `bind`, `listen`, `accept`, `accept4`, and `io_uring_setup`.
  - Writes to `~`, `/etc`, `/nix/store`, `/var`, `/run` fail with `EROFS`; remounting fails.
- **Tradeoff:** sandboxed commands can read SSH keys, cloud credentials, `auth.json`, and `/nix/store`. Never put secrets in the store.
- **Fail closed.** If the sandbox cannot start or lacks a required protection, plan mode errors and never runs unsandboxed. Local MCP servers and subagents inherit the restrictions. Prepare missing Nix packages outside plan mode.
- **One place.** Restrictions live in the core policy gate and the sandbox, not in tool bodies. Beyond refusing mutating tools, the gate refuses calls whose arguments cross the boundary: a `background` shell command and a `worktree` or `integration` child spawn. A subagent or local MCP server cannot bypass it.

---

## D09 — Sandbox backend

`bwrap` is the sole backend in `dx-sandbox`: unprivileged, `--unshare-all` (user, mount, PID, IPC, UTS, network), seccomp socket denial, `--ro-bind-fd` for `/` and each submount (descriptor pinning removes path-swap TOCTOU), disposable tmpfs `/tmp` and `/var/tmp`, and the reduced environment via `execve`. The Nix package bundles it; `Bubblewrap::discover()` resolves `bwrap` on `PATH` and nothing else. `nsjail` is a possible future backend, not a parallel implementation. A missing or failing `bwrap` fails plan mode closed.

---

## D10 — MCP

Local stdio and remote Streamable HTTP **tools** via `rmcp` 3.11.

- **Protocol and TLS.** `Auto` lifecycle: probe `server/discover` (stateless 2026-07-28), fall back to `initialize` (up to 2025-11-25) on the same connection. Remote uses `reqwest` with bundled `webpki-roots`. `AsyncRwTransport` plugs into `SandboxedProcess` stdio.
- **Config.** `[mcp.servers.<name>]` from user, `--config`, or a trusted project (D02) with either `command` (optional `cwd`) or `url`; both or neither is a startup error. Credentials are env var **names** only (`pass_env`, `bearer_token_env`, `headers`), read at spawn; a missing variable fails that server naming it. Local children get only `PATH`, `HOME`, `TMPDIR`, plus `pass_env`; all credential names join the shell deny list. URLs must be HTTP(S) without userinfo. A bearer token or header mapping requires HTTPS, except a literal loopback IP (direct, no proxy). Credentialed connections never follow redirects.
- **Naming.** `mcp__<server>__<tool>`, byte-wise sanitized to `[A-Za-z0-9_-]`, capped at 64 characters (truncate the tool part plus a short hash; collisions get a numeric suffix and a warning). `tools/call` maps back to the original name.
- **Lifecycle.** Tools live in the shared `ToolRegistry` and a dynamic `<mcp>` block under `<tools>`. Servers start concurrently; `mcp.startup_timeout_ms` (default 12 s) bounds initialization and discovery separately per server; failures warn once and the run continues. Servers shut down on drop or session switch.
- **Mode switches.** Entering Plan is refused while a managed coding process or child agent runs. A switch either way replaces the MCP generation: cancel pending discovery, close old handles, retire old local servers, then announce the mode. If local retirement cannot be confirmed, the mode stays and retired tools are not restored. Remote sessions close best-effort in the background. Prompts wait for the new generation. This manages dx's connections; it does not contain programs started earlier in Coding. `/new` and `/resume` don't restart MCP.
- **Plan mode.** A local server runs only with `plan = "read-only"`, inside the sandbox with `pass_env` withheld; launchers like `npx` usually fail there, and the error suggests a `url`. Without a sandbox a trusted local server does not start; an untrusted one is skipped with a warning and its tools are absent. A remote server reconnects only with `plan = "read-only"` (`ToolEffect::ReadOnly`), otherwise it is skipped. There is no per-call gate: trusting a remote server accepts its side-effect risk.
- **Results.** Content is walked in order: text verbatim, image/audio as size-and-type placeholders, resource links as URIs, `structuredContent` as JSON only if no block produced text. `isError` marks failure; output truncates to `shell.max_output_bytes`. Arguments must be a JSON object. Cancelled calls are indeterminate and never replayed. Servers needing interactive OAuth fail naming `bearer_token_env`.
- **`/mcp`.** One row per configured server from the TUI-only `McpSnapshot`: name, `ready`/`skipped`/`failed`/`stopped`, tools, and a reason. Before startup settles it says "starting MCP servers…"; a failed startup task shows servers as `failed`; a session switch shuts servers down and shows `stopped`. "No MCP servers are configured" is reserved for empty config.
- **Out of scope for 0.1.0:** resources, prompts, sampling, elicitation, tasks, legacy HTTP/SSE, interactive OAuth.

---

## D11 — Sessions, context, usage

- **Limits.** Turns are unbounded unless `agent.max_steps`/`--max-steps` is set. Journals can hold sensitive data and are the user's to delete.
- **Journals.** Versioned append-only JSONL under `$XDG_STATE_HOME/dx`, private permissions. The session ID exists at startup; `journal.jsonl` is created on the first record. Records carry a Unix timestamp. Durability barriers: a dispatch intent before its call runs, a step's records before the next model request, a turn's last records before it is reported finished; queue changes, settings changes, and attachments are durable as recorded. A queued follow-up is consumed by the user-message record carrying its ID, so a crash neither loses nor duplicates it, and the older separate-record format still resumes without replay. Attachments are stored separately under random names, never overwriting. History survives compaction, with a 128 MiB load cap (actionable error beyond it).
- **Member and swarm records.** The root journal carries the roster: `member_added` with the whole spawn request (role, prompt, profile, isolation, worktree), `member_state`, `member_model`, `member_removed`, and one `agent_finished` per turn with that turn's report summary. A swarm adds `swarm_started`, `board_post` (written before the post is delivered), `board_read` (a reader's cursor), `swarm_done`, `swarm_budget`, `swarm_spend`, `swarm_integration` (once, when the first worktree member creates the branch), and `swarm_finished`. Each member keeps its own journal, now spanning every turn it ever runs, and a restored member replays it. Status words are `working`, `sleeping`, `paused`, `failed`, and `removed`; an unrecognised status word in an `agent_finished` record restores the member as `paused`.
- **Roster restore.** Resume rebuilds the roster from those records: a member recorded `working` comes back `paused` with an interrupted, outcome-unknown notice, a sleeping member stays sleeping, and no turn is ever replayed. A member runs again only when something wakes it (`agent_steer`, `@name`, or a board post that addresses it). Its swarm comes back with its board, read cursors, spend, phase, and integration branch. `/new` and a session switch restore nothing from the session left behind.
- **Listing.** `/sessions`, `/resume`, `dx sessions` list only sessions with a user prompt, newest first by last message age (then mtime, then header).
- **Signed turns.** Provider-signed assistant turns carry opaque continuation state, replayed only by the exact route and model that produced it, never shown or logged, and stripped from summaries and side questions. A build older than a dialect may not read its journals; dx never discards the state or replays it elsewhere. If a provider rejects a signature, start a new session: dx cannot rewrite the turn or move it. Google side questions are provisional (not verified against live inference).
- **Recovery.** Writes are serialized and guarded against concurrent writers. A torn trailing record recovers without replaying actions; an earlier malformed record is reported; an unknown tool outcome is reported as ambiguous, never replayed.
- **`recall`.** Searches prior journals on demand: user prompts and assistant text only (no tool calls, skill wrappers, or the current session). Defaults to the current root; `scope = "all"` spans projects. No index, no model call; returns ranked excerpts (session ID, age, mode, title, role). Budget: newest-first, ≤200 journals, 2 MiB each, 32 MiB total, reporting skipped older sessions and ignoring malformed lines. A journaled `recall` records only the query and excerpts.
- **Compaction.** Limits come from the merged catalog (including vendor-prefixed IDs), overridden by `agent.context_limit`. The latest provider usage is the baseline; only later messages are estimated. It triggers when estimate + reserve ≥ limit, where the reserve is 16,384 tokens (a quarter of a window too small for that), raised to the request's output budget when larger; a budget at or above the window falls back to the quarter-window share instead of disabling compaction. It keeps ~20,000 recent tokens verbatim, cutting at user/assistant boundaries (a larger reserve shrinks the kept suffix to at most half of what the reserve leaves; budgets scale on small windows; split turns summarize an ordered prefix). A summarize request's output cap is the room left after its input, never above the configured budget nor below 1,024 tokens, so `input + max_tokens ≤ window` whenever possible; an input larger than the window minus the floor fails closed with the provider's error. Every attempt is journaled before dispatch and each chunk's usage is recorded as it arrives (unknown if absent), so a failed or cancelled compaction still accounts for billable attempts. Errors are reported, never silently dropping history.
- **Side requests (`/btw`).** Built outside the agent loop from the idle conversation or the running turn's latest dispatched context. One `model_attempt` is recorded before dispatch, and one `usage` record of kind `btw` if usage was observed, even if the stream errors or is cancelled. No messages, tools, or replay.
- **Usage.** Input/output tokens and cost per request, session, model, and subagent (including compaction), plus cross-session totals. Repeated records for one provider generation are deduplicated while distinct billable attempts are kept. Missing values are unknown or partial, never zero (a trailing `+` marks a partial total). `dx usage --rebuild` scans journals under the ledger's writer lock, so concurrent recording is neither overwritten nor double counted.

---

## D12 — Skills

- A skill is a directory with `SKILL.md` (name, description, instructions) and optional files.
- **Precedence:** project `.dx/skills` > user `$XDG_CONFIG_HOME/dx/skills` > system `/etc/xdg/dx/skills` > `skills.paths` in order. Name collisions warn.
- **Loading.** Descriptions appear in `<skills>`; full text loads on demand via `skill` or `/skill <name> [prompt]`, rendered as a `skill` card (rebuilt on resume; a prompt submits in the same turn). The wrapper states whether a user or the model loaded it, so a model-chosen skill never reads as a user instruction; `name`/`root` values are XML-escaped. Skills cannot weaken plan-mode or sandbox policy, and their scripts run under normal tool policy.
- **Install.** The Git installer takes an optional revision (resolved and recorded if omitted) and subdirectory. Installs and updates are explicit, never run repo scripts, reject path traversal, and refuse to overwrite unmanaged or Nix-managed skills.

---

## D13 — Tasks, members, and swarms

- **Task graph.** States `pending`, `in_progress`, `completed`, `cancelled`, with dependencies and optional owner or agent ID. Blocked is derived from incomplete or missing dependencies; cycles are rejected. Spawning creates a task; standalone tasks work. The graph is rebuilt from the journal (creation records carry the task ID so gaps never renumber; older ID-less records restore by position). A change is journaled to the session whose graph it belongs to; a child outliving a session switch cannot touch the new graph.
- **Member runtime.** A child is a long-lived member: it runs a turn, reports when the turn ends, and sleeps without spending tokens until something wakes it. States are `working`, `sleeping`, `paused`, `failed`, and `removed`; a member waiting for a concurrency slot is sleeping and reads `sleeping (queued)`. A name is `[a-z][a-z0-9-]{0,23}`, `all`, `user`, `coordinator`, and `dx` are reserved, and an id `a<N>` also works as an address.
- **Roles and spawn entries.** Roles (global, project, or ad hoc) set instructions, tools, and default isolation. An entry may pin `model` (`route:model-id`), `reasoning_effort`, `system_prompt`, `tools`, and `isolation`, and in a swarm also `brief` and `swarm`; `name` gives the member a public name, and `name` with `count` starts the numbered group `name-1..name-N`. At most eight members start per call after expansion, and a name or group must be unique among the members that are not removed. Omitted model or effort inherits the parent's live selection; an effort the model lacks is refused, not clamped. `prompt` is the child's complete first user message; `system_prompt` is its own section after the inherited prompt, identity, role instructions, and worktree notice. Every entry resolves before the batch allocates IDs, creates tasks or worktrees, journals, or starts anything, so a refusal leaves nothing behind. An unlisted pin keeps fallback metadata (never another route's row); an unauthenticated route is refused.
- **`tools` syntax** (roles and entries alike). Omitted inherits (the eligible parent tools for a role, the role's list for an entry); `[]` is none; a plain list replaces with the eligible tools it names; `+name`/`-name` entries edit the whole set they apply to. Mixing plain and signed names, an empty name, a bare sign, or both `+x` and `-x` is refused; repeats are idempotent. The result is intersected with the parent's registry minus excluded tools, so a child never gains a tool the parent lacks or one disabled or excluded.
- **Single level.** `spawn_agents`, `agent_steer`, `agent_remove`, `agent_update`, `agent_wait`, `agent_status`, `ask_user_question`, and `present_plan` never reach a child, which has no question router. A swarm member receives `board_post` and `board_read` whatever its role lists, and `swarm_land` when it works in a worktree of its own. Children run in separate contexts and inherit the parent's mode and sandbox. A role with `bash` is not a read-only boundary.
- **Built-in roles** (installed for any name configuration leaves absent): `general` (shared, every eligible tool), `researcher` (shared; `read_file`, `bash`, `recall`, `skill`), `reviewer` and `architect` (shared; researcher's tools), `verifier` (shared, raised to `integration` inside a swarm; plus `process_*`), `implementer` (worktree; verifier's tools plus `write_file`, `edit_file`, `apply_patch`). `spawn_agents` lists them with purposes. A configured role of the same name replaces a built-in entirely; built-ins skip layer merging, and withholding a tool a built-in names narrows silently.
- **Waking and concurrency.** `agent_steer(agent, message)` wakes a sleeping or paused member with a message and returns immediately; a working member takes the message as its next turn's input. It is refused for a `removed` or `failed` member, and an address that names several members is refused by naming them. Working members, plain and swarm, share `agents.max_concurrent` (4); a wake beyond it waits in arrival order and shows as `sleeping (queued)`. Spawns count against `agents.max_spawns_per_turn` (16) and are refused past it, while a spawn beyond `max_concurrent` queues rather than failing. `agents.wake_on_finish` (on by default, opt-out) wakes an idle parent to deliver a member report or a board post addressed to it; off delivers before the next prompt. `agent_wait(agents?, timeout_ms?)` returns with the report of the first listed member that ends a turn, not the last, and lists the members still working (120 s by default, `0` waits indefinitely; a member that owes nothing reports at once). In a swarm it also returns as soon as a board post addressed to the coordinator arrives, carrying those unread posts in the same notice envelope and advancing the coordinator's read cursor, so they are not delivered again at a turn boundary or after a resume; `agent_status(agents?)` reports state, model, turns, elapsed time, steps, and worktree without waiting.
- **Model changes and removal.** `agent_update(agent, model?, reasoning_effort?)` repins an idle member — sleeping and not queued, or paused — with the same validation as a spawn, and the member keeps its conversation. `agent_remove(agents)` is permanent: it cancels an in-flight turn (outcome unknown, never replayed), cancels an open task while keeping a completed one, and deletes nothing, so the journal, worktree, and branch stay.
- **Pausing.** Exit, `/new`, `/resume`, and a session switch pause every affected member: the in-flight turn is cancelled, the member is journaled `paused` with an outcome-unknown notice, and input buffered behind the interrupted turn is dropped. Interrupting the coordinator's own turn (`Esc`) does not pause them; `Ctrl-C` does. Unread board posts survive it: a member's read cursor moves when a post is handed to it as the input of a turn that starts, or when it reads the board itself, so the next wake carries what it never saw. Entering plan mode, and re-opening a session whose journal failed, are refused while a member is working. Nothing runs for an inactive session; earlier background processes keep running and stay listable, but their later exits neither notify nor wake the new session.
- **Notices.** Delivered as user-role messages with no synthetic tool-call ID, one per end-of-turn report. Free-text fields and output tails are escaped against forged closing tags; summaries truncate at 8,000 bytes. A turn an interruption cut short reports the steps it took and a summary that says it was interrupted, with the last assistant text as what it last said. The user-role envelope is a documented limitation, never an authorization input. Journal and provider request keep the envelope unchanged; only the display decodes it (resume draws a card with id, state, exit code/signal, elapsed, size, command, and tail; unparseable text stays a plain row). A board notice draws as a `Swarm <name> · board` card with its decoded posts, in the session and in a member view, whether it is restored or steered in live; it is never shown as a user prompt.
- **Swarm.** `/swarm [--budget <usd>] <task>` makes the root a coordinator and submits the task wrapped in coordinator instructions, drawn as a swarm card. One swarm is active per session; a second start is refused until `/swarm finish`, and a session with child agents disabled (`agents.enabled = false`) cannot start one. Every `spawn_agents` entry joins it unless it sets `swarm: false`, and each member's `brief` (or its prompt's first paragraph) is posted to the board from `@coordinator`. The coordinator delegates over the board and keeps all its own tools; only it may post `done: true`, which stops the watchdog without retiring members.
- **Board.** One journaled board per swarm. Posts are numbered in arrival order, timestamped, and journaled before delivery; they address member names, groups, `all`, `coordinator`, or `user`. An addressed member is woken with every unread post that names it, each cut at 8,000 bytes in the notice while the board keeps the full text. A member's read cursor moves when a turn starts with the post, or across the contiguous run a `board_read` returned, and a wake it has buffered behind a running turn but already read is dropped at the end of that turn instead of buying another one; steer text and unseen posts still start the next turn. There are no private member-to-member messages, and `@dx` (watchdog, budget) posts are distinguished from `@user` ones. `board_read(since?, from?, limit?)` returns the whole board after a cursor (20 posts by default, at most 100); a finished swarm's board is read-only history.
- **Watchdog.** Code, not a model: while the swarm is live with at least one member, nothing working or queued, and the coordinator's own turn is over, dx posts once from `@dx` to `@coordinator` naming what each member last owed. A turn blocked in `agent_wait` counts as over: it waits for a report or a post, and the chase is the post that ends it. It fires only after the swarm has stayed quiet for 30 s continuously, so a member that just stopped and a coordinator that is thinking never produce a chase, and a member's next post re-arms it. A pause the user caused (`Ctrl-C`, quit, an interrupt while the journal is blocked) holds it off entirely until the swarm moves again: a member's post, or a wake that hands a member work (a coordinator's post, `agent_steer`).
- **Budget.** `[swarm] budget_usd` (default `5`, a positive decimal string), `/swarm --budget <usd>`, or `/swarm budget <usd>` mid-run, which refuses an amount below what the swarm already spent. Spend is the coordinator's turns since the swarm started plus every swarm member's requests; a request whose cost the provider does not report counts as $0 and dx warns once. A spend record and its event are written when the total actually moves, not once per request, so a zero-cost request costs no journal record. Exhaustion posts once from `@dx` to `@all` and pauses every working member after its current step, never mid-tool; a turn that starts while the budget is spent ends as paused before it makes a request. Raising the budget wakes nobody.
- **Finish.** `/swarm finish` (user only) marks every swarm member `removed` — cancelling in-flight turns, outcomes unknown, never replayed — makes the board read-only history, and reports the name, the spend of the budget, each member's state and worktree, and the integration branch. Nothing is deleted, and a new `/swarm` can then start.
- **Plan mode.** A read-only investigation swarm works: its members coordinate over the board and run sandboxed. The policy gate refuses `worktree` and `integration` isolation and `swarm_land`; switching into plan mode is refused while any member is working; a sleeping coding member woken in plan mode runs under the plan policy.
- **Limits.** Default 4 concurrent members and 16 spawns per root turn. `agents.max_depth` is ignored with a warning. Each member has its own journal and ledger-attributed usage. Child IDs never repeat in a session: resume allocates above every existing journal, worktree, and `dx/<session>/` branch.

---

## D14 — Worktrees

- Subagents share the workspace by default (warm caches; writes can conflict). `implementer` defaults to a worktree; `isolation = "shared"` on an entry overrides.
- `isolation = "worktree"` creates a Git worktree at `HEAD`; without a usable repo and commit the spawn errors rather than falling back. Inside a swarm the member is cut from the integration tip instead (below).
- **Clean tree required.** Staged, unstaged, or untracked changes refuse the spawn with an error naming the paths (no prompt, and silently using `HEAD` would drop work). Ignored files never block, though their absence is noted. dx never stashes, resets, commits, or alters parent work.
- **No auto-merge.** Worktrees and branches are reported and preserved; integration is the user's. `agents.shared_target_dir` lets parallel Rust builders share a `CARGO_TARGET_DIR`.
- **Naming.** `<state>/worktrees/<session>/<agent>` on branch `dx/<session>/<agent>`. In-process `/resume` or `/new` rebinds prefix, root, and task graph together, so later children use the current session and allocate above its preserved worktrees and branches.
- **Swarm integration branch.** The first member of a swarm that needs a worktree creates `<state>/worktrees/<session>/swarm-<name>` on `dx/<session>/swarm-<name>` at `HEAD`, under the same clean-tree rule; later worktree members are cut from its tip. `isolation = "integration"` runs a member inside that worktree instead of one of its own (a `verifier`'s default inside a swarm) and gets no `swarm_land`, because it has nothing separate to land; the spawn is refused while no swarm is active.
- **`swarm_land`.** Commits everything in the member's worktree as `@<name>: <summary>` (a summary the model already signed with its own name is signed once), rebases it onto the integration tip, then fast-forwards the integration branch `--ff-only`. A rebase conflict aborts the rebase and returns the conflicting files with the member's branch intact, a dirty integration worktree refuses, and a success posts the diff summary to `@coordinator`. The user's checkout, branch, index, and stash are never touched, and neither removal nor finish deletes a worktree or branch.

---

## D15 — Nix, performance, quality

- **Nix.** A `dx` package plus NixOS and Home Manager modules compatible with writable user skills. Don't assume Nix on other platforms; in coding mode `nix shell nixpkgs#<pkg> -c <cmd>` can supply missing tools.
- **Performance.** Measure optimized builds on target hardware: warm startup, input-to-render p50/p95 under streaming, idle and peak memory, binary size. Baselines come before budgets; investigate regressions rather than cutting features.
- **Benchmarks.** `divan` benches (`cargo bench`) cover a 20 KB markdown delta, a 256 KB tool body, a mention keypress over a large tree, and an 8 KB prompt. They are a signal, not a CI gate.
- **Tests.** Deterministic, with fake provider streams, loopback and stdio MCP servers, temp Git repos, fake clipboards, and controlled processes. No network or paid calls; live smoke tests need explicit authorization.

---

## D16 — Guarantees and limits

Weakening an enforced property, or quietly claiming a non-guarantee, is a defect.

### Enforced

- **Project authority requires trust.** `provider.base_url`, `provider.model`, `skills.paths`, `ui.notify_command`, `[mcp.servers.*]`, and `agent.mode = "coding"` from a project apply only after trust bound to the config file's SHA-256.
- **Restricted layers cannot raise spend or widen policy.** They may lower child limits, output budget, reasoning effort, and shell cap but never raise them; system config never grants authority; an untrusted project can at most tighten to plan.
- **Plan mode cannot mutate local state.** File tools, the policy gate, and Bubblewrap block project and host writes, network, and host sockets.
- **Plan mode fails closed.** If the sandbox cannot start, planning shells and local plan-mode MCP servers error instead of running unsandboxed.
- **No replay on doubt.** Journals record dispatch intents and results; indeterminate outcomes are reported, never retried. A provider retry is not a replay: the rejected request generated nothing and dispatched nothing.
- **Children cannot escalate.** Child tools are the role's effective list (after any entry `tools`) intersected with the parent's registry minus delegation and user-interaction tools; mode and sandbox are inherited. Swarm members additionally receive the board tools, and `swarm_land` in a worktree of their own.
- **A member turn is never replayed.** A member recorded `working` comes back `paused`; its interrupted turn's outcome is unknown and nothing reruns it. A member continues only when woken.
- **An unavailable conditional tool cannot be called.** The gate denies a tool the request did not offer, before its body runs, and journals the denial.
- **Board notices cannot be forged.** Every attribute and post body is escaped against closing tags, and a notice truncates each post at 8,000 bytes.
- **A swarm never touches the user's checkout.** Landings commit, rebase, and fast-forward in dx's own worktrees; a conflict or a dirty integration worktree refuses, and every worktree and branch is preserved.
- **An untrusted layer cannot raise the swarm budget.** It may lower `swarm.budget_usd`, never raise it.
- **The budget stops at a step boundary.** Exhaustion pauses each working member after its current tool finishes; no tool is killed mid-run.
- **Child work is never merged.** Worktrees and branches are reported and preserved.
- **Credentials stay out of config.** MCP credentials are env var names only; provider keys come from the environment or owner-only `auth.json` and are never printed, logged, journaled, or put in Nix build inputs.

### Not guaranteed

- **Coding mode is not a security boundary.** No sandbox, approval gate, or classifier.
- **Reads are not confined in plan mode,** and sandboxed shells can read the host. Never put secrets in the Nix store.
- **Remote MCP side effects cannot be enforced** for servers trusted in plan mode.
- **Credential filtering is not isolation.**
- **Shared-workspace subagents can conflict.**
- **A swarm can overshoot its budget by one step per working member,** and a request whose cost the provider does not report counts as $0, so spend is a lower bound.
- **A verifier is not a read-only boundary.** `isolation = "integration"` places the member inside the worktree the user reviews: it can write there, and a landing then refuses a dirty integration worktree rather than repairing it.
- **Sandboxing is not kernel-exploit immunity,** and it doesn't protect data already sent to a provider.
- **Estimates are estimates.** Context budgets and usage can be partial; unknowns are reported as unknown.
