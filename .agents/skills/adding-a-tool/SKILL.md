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

1. **Own the metadata** next to the implementation. Follow `ReadFileTool` in `crates/dx-tools/src/read.rs`: implement `BuiltinTool` with `const META: ToolMetadata`, return `Some(&Self::META)` from `Tool::metadata()`, and use `Self::META.name.to_owned()` in `spec()`. Keep `log_name: false` unless the fixed built-in identity is explicitly approved for logging. Never trust a provider name or arguments for this.
2. **Register once for ordinary built-ins.** Declare/export the type in `crates/dx-tools/src/lib.rs` and add it to `builtins!` (unit type or `Type(resource)` for `Type::new(resource)`). This generates registration, names and static metadata. Do not edit generated inventories or add a string to config, prompt or TUI tables.
3. **Session-owned constructors** stay in `crates/dx-session/src/compose/tools.rs` at the right phase for snapshots and child inheritance. Include `Type::META` in the session slice in `config::tool_metadata()` so disabled tools still validate and old journals render without constructing a tool. Check role permissions and `ALWAYS_EXCLUDED_CHILD_TOOLS` separately. Metadata never grants access.
4. **Prompt**: set `guidance: Some((position, "short summary"))` with a unique position preserving existing order. Use `None` only for intentionally omitted summaries. Static and conditional guidance use registered tools and availability, not the full metadata inventory. Leave MCP names, schemas and rendering dynamic.
5. **Presentation**: supply a short `label` and reuse a `ToolAction` for grouped calls; `None` keeps a separate card. Provide typed `ToolDisplayFacts` from the tool rather than parsing output in the TUI. Keep new journal fields optional, serde-defaulted and free of sensitive data. For running calls and old journals use structured arguments (see `attach_spawn_facts`); prefer producer facts when present. Only add specialized rendering where reusable components do not suffice. Unknown tools must still render generically.

## Tests

- `crates/dx-tools/tests/tools.rs` (or module tests): arguments/errors, effects, limits, truncation, cancellation, plan denial.
- `crates/dx-core/src/policy.rs` or `crates/dx-core/tests/agent.rs` for policy/availability/dispatch behavior.
- `crates/dx-session/src/system_prompt.rs` metadata uniqueness and guidance coverage; test display for running, completed and restored calls in `crates/dx-tui/src/`; `crates/dx-session/src/runtime/tests.rs` and `crates/dx/tests/headless.rs` for registration, config disable, child inheritance, and end-to-end behavior.
- Use loopback mocks and temp dirs; no live providers.

## Pitfalls

- Withholding happens at registration (`ToolRegistry::without`); a tool registered later must be withheld again and is invisible to already-snapshotted children.
- Duplicate registration overwrites by name; avoid collisions and test name uniqueness where multiple paths register.
- Do not auto-retry work that violates the journal intent/result contract; interrupted dispatch is not replayed automatically.
- Keep schemas and descriptions small; tool schemas are part of every request and cache prefix.
- Update `docs/design.md` and `docs/configuration.md` when tool behavior or configurable names change.
