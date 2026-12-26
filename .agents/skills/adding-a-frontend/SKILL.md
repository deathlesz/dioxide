---
name: adding-a-frontend
description: 'Add or change a dx frontend (CLI/headless/TUI/editor/ACP) by wiring it to the shared dx-session runtime. Use when building a new interface or changing the session/frontend boundary.'
---

# Adding a frontend

Read `docs/architecture.md`, `docs/design.md`, and the session-runtime boundary docs. A frontend consumes `dx-session`; it must not call providers or tools directly, write session journals, or reimplement agent/turn policy.

## Existing examples

- `dx-headless` (`crates/dx-headless/src/{run,output,exit}.rs`) — minimal noninteractive consumer. Good starting point: `OpenOptions`, `SessionHandle`, one ordered event pump, text/JSONL renderer, signals, exit codes.
- `dx-tui` (`crates/dx-tui/src/{run,session,bridge,state,ui}.rs`) — full interactive consumer: command queue, watches, question routing, ordered admission, terminal state/rendering, image/clipboard/notifications.
- Binary wiring lives in `crates/dx/src/main.rs` (`run_tui`, `headless_inputs`, `apply_auth`, startup/trust/instructions).

## Wiring checklist

1. **Compose startup inputs** in the binary (or a shared helper): `Settings`, `StatePaths`, `AuthSources`, project/startup instructions, trust decision, model/mode inputs, and remembered-model behavior. Reuse existing startup code instead of duplicating config/trust/auth resolution.
2. **Build `dx_session::runtime::OpenOptions`**:
   - `OpenTarget::{New, Resume}` and explicit/idle behavior.
   - `Capabilities`: `QuestionRouter` (route `QuestionRequest` to your UI) or `questions: None`; `IdleWake::{Automatic, CallerDriven}`; `ResumeRestrictions`.
   - `Services`: auth sources, catalog, instructions; explicit model/mode and remember-model flags.
   - Call `dx_session::open(options)` and keep `SessionHandle` non-cloneable.
3. **Consume the one ordered stream** (`SessionEvents`): respect sequence/epoch, distinguish `EventKind::Agent` from `Transition`, and handle `AgentEvent` plus session transitions in order. Do not skip, reorder, or attach multiple independent readers.
4. **Use typed commands and watches**:
   - Submit prompts with `handle.submit(...)`; use handle methods for steer, queue, cancel, mode/model switches, skills, fork/rewind/handoff, login/logout, MCP, swarm, and limits.
   - Read replaceable state through `SessionHandle::watch_*` snapshots (`Versioned<T>`); guard against stale epochs like `dx-tui/src/bridge.rs` `EpochGate`.
   - Wait for catalog/MCP discovery before submitting if the frontend has no input queue (headless pattern); an interactive frontend can queue.
5. **Lifecycle and errors**: handle cancellation, `finish_run`, `shutdown`, signals (129/130/143), writer failure/backpressure, and draining final output. Never block cleanup on a slow consumer. Report warnings returned by `open` once, without duplicating runtime events or leaking secrets.
6. **Presentation**: keep terminal/editor rendering and input state in the frontend. Use `AgentEvent`/transitions/snapshots; do not add frontend-private fields to the public JSONL schema. Route questions; cancel outstanding questions when their turn ends.
7. **Auth and menus**: subscription/key login flows are frontend UI over runtime auth commands/snapshots (`AuthSnapshot`, login snapshots). Credentials in transit use `Secret` and are dropped/wiped.
8. **Tests**:
   - Session/adapter behavior in `dx-session/src/runtime/tests.rs`.
   - Frontend state/rendering without a terminal where possible (`dx-tui/tests/render.rs` style).
   - End-to-end PTY only for wiring (`dx/tests/pty.rs`) or subprocess tests for CLI/headless (`dx/tests/headless.rs`).
   - Verify resume, cancellation, stale snapshots/events, question handling, signal shutdown, and isolated temp XDG/project paths. No live providers.

## Pitfalls

- Do not move execution, journaling, discovery, or policy into the frontend, and do not add frontend dependencies to `dx-core` or `dx-session`.
- `dx run` intentionally refuses `/swarm` and active-swarm resume; if adding a capable frontend, preserve or deliberately extend `ResumeRestrictions` and document it.
- Startup warnings are data (`handle.warnings()`/`StartupInfo`); presentation differs between TUI and headless to avoid polluting output.
- Any change to `AgentEvent` or JSONL output must update `dx-core/tests/contracts.rs`, docs/design, and relevant frontend renderers.
- The `dx` binary currently owns config/trust/auth composition; factoring shared startup wiring should happen in `dx-session` only if needed and without pulling terminal/CLI dependencies into it.
