---
name: adding-a-tool
description: 'Add or change a model-callable tool in dx: schema, effects, policy/plan behavior, codemode limits, registration, prompt guidance, and tests. Use when adding a built-in or conditional tool.'
---

# Adding a tool

Read `docs/architecture.md` and `docs/design.md` (D06, D08, D10, D13) first. Implement built-ins in `dx-tools` unless the tool is MCP-backed (`dx-mcp`) or core-level.

## Contract and policy

- Implement `dx_core::tool::Tool` (`crates/dx-core/src/tool.rs`):
  - `spec()` returns a unique name, concise description, and strict JSON schema (`additionalProperties: false`).
  - `effect()` is one of `ReadOnly`, `Mutating`, `Process`, or `Control`. `Policy::evaluate` uses it centrally; never bypass the policy gate.
  - `availability()` defaults to `Always`; use `Offered`/`Unavailable(reason)` for state-dependent tools so prompt rendering and dispatch agree.
  - `plan_mode_denial`/`denial_reason`/`plan_tool_denial` explain plan-mode denial when argument-specific or unconditional.
  - `codemode_can_overlap()` defaults to read-only; keep overlap rules accurate.
  - `execute()` uses `ToolContext` services, returns `ToolOutput` or a meaningful `ToolError`, and propagates cancellation. Do not put display-only data in model-visible content.
- `ToolContext` provides project/launch dirs, mode, agent id, sandbox, read scope, question router, progress reporting, search scope, and workdir facts. Use those instead of global state.
- Tools must not call providers directly or print secrets; use shared truncation/redaction/atomic-write helpers.

## Registration and guidance

1. **Static built-ins**: implement in `crates/dx-tools/src/<name>.rs`, export from `lib.rs`, add `register(...)` in `builtin_registry`, and add the name to `BUILTIN_TOOL_NAMES`.
2. **Session/conditional tools**: register in `crates/dx-session/src/compose/tools.rs` (`ToolSet::new`, `ChildInputs::install`, or the appropriate ordered point). Registration order matters for snapshots and child inheritance.
3. **Config validation**: add the name to `known_tool_names()` in `crates/dx-session/src/config.rs` so `[tools] disabled` accepts it. If it must never reach children, add it to `ALWAYS_EXCLUDED_CHILD_TOOLS` in `dx-core/src/subagent.rs`; otherwise verify role tool inheritance.
4. **Prompt guidance**: add a `TOOL_GUIDANCE` row in `crates/dx-core/src/prompt.rs` for static/session tools. Tests in `dx-session/src/system_prompt.rs` enforce coverage and reject stale rows. Conditional tools use their offered guidance/description; MCP tools belong in the dynamic MCP block.
5. **UI/commands**: tools generally need no TUI command; if a user-facing inspector is needed, update state/rendering and tests. Usage/status facts come from typed tool output/facts, not scraping rendered text.

## Tests

- `crates/dx-tools/tests/tools.rs` (or module tests): arguments/errors, effects, limits, truncation, cancellation, plan denial.
- `crates/dx-core/src/policy.rs` or `crates/dx-core/tests/agent.rs` for policy/availability/dispatch behavior.
- `crates/dx-session/src/system_prompt.rs` guidance coverage; `crates/dx-session/src/runtime/tests.rs` and `crates/dx/tests/headless.rs` for registration, config disable, child inheritance, and end-to-end behavior.
- Use loopback mocks and temp dirs; no live providers.

## Pitfalls

- Withholding happens at registration (`ToolRegistry::without`); a tool registered later must be withheld again and is invisible to already-snapshotted children.
- Duplicate registration overwrites by name; avoid collisions and test name uniqueness where multiple paths register.
- Do not auto-retry work that violates the journal intent/result contract; interrupted dispatch is not replayed automatically.
- Keep schemas and descriptions small; tool schemas are part of every request and cache prefix.
- Update `docs/design.md` and `docs/configuration.md` when tool behavior or configurable names change.
