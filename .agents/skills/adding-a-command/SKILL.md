---
name: adding-a-command
description: 'Add or change a dx command: TUI slash commands, palette/help entries, session actions through the actor, or CLI subcommands. Use when adding a user-invoked command.'
---

# Adding a command

Read `docs/architecture.md` and `docs/design.md` first. Decide whether the command is a TUI slash command, a `dx` CLI subcommand, or both; do not put frontend-only behavior into `dx-core` or `dx-session`.

## TUI slash commands

The path is: command table -> validation/prefill -> handler -> bridge `TuiCommand` -> session adapter -> `SessionHandle` -> actor command -> state/events.

1. **Declare** the `CommandSpec` in `crates/dx-tui/src/commands.rs` `COMMANDS`: `name`, `usage`, `hint`, `description`, and value specs if applicable.
2. **Validate arguments** in `argument_rule`, `group`, `shortcut`, `valid_token_command`, and `invalid_token_decision` as needed. Invalid commands or missing required args must show usage and send nothing; commands with no args must run rather than prefill.
3. **Handle** the command in `crates/dx-tui/src/run/commands.rs` `dispatch_command_with_delivery`.
4. **Bridge session actions**:
   - Add a `TuiCommand` variant in `dx-tui/src/bridge.rs`; update signal special-casing in `TuiCommandSender::send` if needed.
   - Classify ordered vs parallel in `dx-tui/src/session.rs::is_ordered_command` and any dispatch gate. State-mutating commands must not race events or queued skills.
   - Map `TuiCommand` to `SessionHandle` in `session.rs::dispatch`.
   - Add a typed method on `SessionHandle` (`dx-session/src/runtime/handle.rs`), an `ActorCommand` variant and handler in `runtime/actor.rs`, and publish snapshots/transitions so all frontends see the result.
   - Use the actor/session for state changes and provider/tool logic. Errors must reach the user as actionable messages.
5. **UI/state**: update `state.rs`/`state/*` and `ui.rs`/`ui/*` for dialogs, status rows, or overlays. Palette/help derive from `COMMANDS`; keep ordering/groups sensible.
6. **Tests**:
   - Table/arity/validation invariants in `dx-tui/src/commands.rs`.
   - Handler behavior in `dx-tui/src/run/commands.rs`.
   - Adapter/session behavior in `dx-tui/src/session.rs` and `dx-session` runtime tests.
   - Rendering in `dx-tui/tests/render.rs`; PTY tests in `dx/tests/pty.rs` only for cross-component wiring.
   - If the command changes public behavior, update `docs/design.md` D04 and README commands as appropriate.

## CLI subcommands

1. Add the subcommand and typed args to `crates/dx/src/cli.rs`.
2. Add a `main.rs` `run()` match arm and implementation. Reuse startup/settings/trust/auth helpers; resolve config with `Startup`/`settings_for`.
3. Write output to stdout and diagnostics/errors to stderr; use established exit codes and redaction. Offline commands must not contact providers.
4. Test argument parsing in `cli.rs` and subprocess behavior in `crates/dx/tests/` using `assert_cmd::cargo_bin("dx")`, isolated temp XDG/project directories, and `DX_LOG=off`.
5. Update README usage and `docs/design.md` D04 when the interface changes.

## Design rules

- Prefer reusing an existing command path/handler over adding a parallel one.
- Keep commands thin: validation and presentation in the frontend, policy and durable state in `dx-session`/`dx-core`.
- Long-running actions should be cancellable or settle cleanly through the existing cancel/shutdown paths; report errors without leaking secrets.
- Do not add frontend-only fields to `AgentEvent`; the public JSONL event schema is contract-tested in `dx-core/tests/contracts.rs`.
- Update every exhaustive match and fixed list the compiler or tests require.
