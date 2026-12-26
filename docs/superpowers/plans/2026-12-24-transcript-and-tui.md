# Shared transcript and terminal experience Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make root and agent transcripts correct, compact and inspectable, and give commands, authentication and activity drawers consistent behavior.

**Architecture:** Keep canonical events, conversation and accounting independent of a shared, incrementally updated display projection. Use stable identities for view restoration and input routing. Keep execution and lifecycle changes in the session actor and providers, not the renderer.

**Tech Stack:** Rust (workspace MSRV 1.90), Cargo fast profile, Ratatui, Crossterm, Tokio, serde, syntect, Nix development environment.

**Spec:** [Approved design](../specs/2026-12-24-transcript-and-tui-design.md) · [Offline visual reference](../specs/2026-12-24-transcript-and-tui.html). Read both before editing. Open the HTML directly in Firefox. Black terminal regions are the product; browser controls are not.

## Global Constraints

- Read AGENTS.md first. Never commit, stage unrelated work, stash, reset, merge or revert without permission. A checkpoint below means inspect `git diff --check`, `git status --short` and the task diff, including new files, not a commit.
- Use the flake toolchain; never build under /tmp. No local unsafe allowances. Prefer existing dependencies; any necessary new ones belong in workspace.dependencies. No backward compatibility layer for removed slash forms.
- Use synthetic conversation fixtures, temporary XDG state, loopback providers, injected browser opener, deterministic clocks and barriers. No real credentials, user state, .env, live providers or public MCP endpoints. Never log login links, skill bodies, raw diagnostics or secret tool arguments.
- Preserve model input, accounting precision, tool permissions, truncation limits, cancellation semantics and audit identities. UI labels are not data. Do not scrape rendered text to reconstitute actions.
- Only filtered tests while iterating. Each task gives its primary red/green command; put each new test under the indicated filter (substring, not an exact module path). Run the same command for **every** listed test crate using its package name. Verify nonzero matching tests, intended failure first, all passing after. Characterization cases may already pass; do not break working behavior to manufacture red. No ignored tests.
- Keep tasks sequential at shared boundaries. Update affected constructors, exhaustive matches, existing behavior tests and fixtures with the owning task. Do not weaken existing protection, Unicode, copy, replay, image or performance tests. PTY only for wiring. Stop on unresolved failures and report evidence.
- Names below are proposed new interfaces unless described as existing. Paths inside braces expand relative to the prefix. All paths are relative to the repository root.

## Review Focus

1. A→B→A while a history response is pending: identical thought text and reused call IDs must not reorder or duplicate anything (T06–08).
2. A completed single call expanded before a second dispatch must remain readable after grouping and resizing, including during Ctrl+O (T10–12).
3. A cancelled login URL arriving during a new attempt must neither open nor leak, even when a watch coalesces updates (T05).
4. A skill accepted while a member is busy must not land on root, double-submit at the idle boundary or execute a changed queued payload (T17–19).
5. A stopped MCP server must not admit calls from cloned handles, restart on mode change or replace a new session's server after a late connection (T21–22).

---

## Execution map

Before product edits, record synthetic baseline traces for T01, T03, T06 and T07 using their test fixtures. Compare root and member live, reopened and resumed sequences, including parallel completion order. Keep the fixtures with their owning tasks.

Use one plan with four independently checkable milestones: **I** foundations and authentication (01–05); **II** replay, transcript and swarm (06–14); **III** command and skill delivery (15–19); **IV** drawers and server control (20–23). Review each milestone against the HTML before continuing. Preserve a working tree that builds at each checkpoint. Do not parallelize edits in state.rs, ui.rs, actor.rs or shared event definitions.

**File ownership:** dx-core owns typed payloads, exact money and steering delivery; dx-tools produces file facts; dx-chatgpt owns request/response semantics; dx-session owns history reconstruction, queues, member context and runtime admission; dx-mcp owns connection lifetimes. Under dx-tui/src, state/ holds per-view data, transcript.rs orders and lays out rows, ui.rs owns panel geometry, run/ owns input and session.rs bridges to the actor. Create the focused modules named below only with their first consumer. Put tests in each task's existing inline test modules unless an integration file is named. Reuse fixture setup in adjacent tests rather than introducing a second app harness.

**Test convention:** Names below use descriptive Rust test names; earlier task-number prefixes were replaced by these names. Assertions describe observable outputs, not field bookkeeping. Each Rust assertion below uses local values captured by the named fixture, not new public helpers. Within each task make each independent red → green cycle before starting the next behavior. For tests with several inputs use a table. Run commands from the repo root. When a test spans crates, keep its fixture on the side owning the boundary, not a dependency from core to TUI.

### Task 01: Remove the sidebar; diagnose edge residue

**Files:** Modify `crates/dx-tui/src/{commands.rs,run/commands.rs,run/modals.rs,state.rs,ui.rs,transcript.rs}`; test `crates/dx-tui/tests/render.rs`.

**Interface / dependency:** Keep the existing transcript viewport interface; return the full content width less normal gutters regardless of terminal width.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `edge_repaint_reuses_clean_grid`: Render a wide frame with a line ending in `a`, then a short one, resize across the old sidebar threshold, select, scroll, show/dismiss a modal and switch member. Compare the reused terminal grid to a fresh render of the same state including rightmost cells; preserve intentional `a`, CJK and combining marks.
- [ ] Test `sidebar_removed_from_layout_commands_and_suggestions`: At wide and narrow widths no sidebar content, toggle, palette or slash suggestion exists; task snapshots still reach activity state.
  - Assertion example: `assert_eq!(reused_grid, fresh_grid);`
- [ ] Red: `cargo test --profile fast -p dx-tui edge_repaint_reuses_clean_grid` · `cargo test --profile fast -p dx-tui sidebar_removed_from_layout_commands_and_suggestions`. Verify the missing behavior above.
- [ ] Capture the failing cell coordinates before removal. Compare to the seam in `issue-text-out-of-transcript-and-cancellation-is-not-an-error.png`. If only terminal output diverges, isolate the emitted diff with an existing PTY fixture rather than adding a glyph filter.
- [ ] Remove command, options, stored toggle, startup override, hint and layout branch together. Search `rg -ni 'sidebar|side_panel' crates README.md` for indirect names; don't delete unrelated side requests. Preserve transcript insets and hit regions.
- [ ] If the fresh/reused grids still differ, repair the first incorrect clear/clip boundary. Check old and new widths, not just the final frame. Document if the screenshot cannot be reproduced.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 02: One USD formatter and no ChatGPT usage-token route

**Files:** Modify `crates/dx-core/src/{usage,secret}.rs`, `crates/dx-session/src/{config,providers,compose,children,metrics/limits,spawner,swarm_hub}.rs`, `crates/dx-chatgpt/src/lib.rs`, `crates/dx-tui/src/{ui,ui/usage,state/swarm}.rs`, `crates/dx-headless/src/output.rs`, `crates/dx-tools/src/env.rs`, `crates/dx-core/src/lib.rs`, `crates/dx-sandbox/src/lib.rs`, `crates/dx-session/src/auth.rs`, `crates/dx-tui/src/session.rs`, `crates/dx/tests/doctor.rs`, `README.md`. Delete `crates/dx-chatgpt/src/usage.rs` once unused.

**Interface / dependency:** Add `pub fn format_usd(amount: Decimal) -> String` in dx-core usage. Existing `Decimal::render_fixed(2)` rounds; add currency once. `Route::ChatGpt` returns unavailable without fetching.

**Reference:** [See usage](../specs/2026-12-24-transcript-and-tui.html#usage)

- [ ] Test `usd_formats_exact_amounts_once` and `usd_text_fallback_keeps_currency_prefix`: Table: `0` → `$0.00`, `0.00001` and `0.0099` → `<$0.01`, `0.01` → `$0.01`, `2.17543351` → `$2.18`, `4.999` → `$5.00`. Two `0.006` charges sum before display.
- [ ] Test `chatgpt_usage_unavailable_never_fetches` and `usage_panel_shows_unavailable_provider_and_local_totals`: With or without ChatGPT login the provider area is exactly `Provider usage unavailable`; local totals, other providers, partial `$0.51+`, unknown cost and zero remain distinct. Loopback records no limits request. Session report reads `$2.18 of $5.00`.
- [ ] Test `credential_predicate_covers_exact_and_namespace_names`, `env_filter_isolates_synthetic_namespace_credentials`, `mcp_config_refuses_synthetic_provider_token_in_pass_env`, `mcp_pass_env_rejects_synthetic_provider_token`, `browser_command_removes_inherited_synthetic_credentials` and `the_sandbox_keeps_home_and_drops_session_sockets`: Verify child environment and diagnostics with a synthetic credential matching the protected provider namespace, without retaining the retired key as a literal.
  - Assertion example: `assert_eq!(format_usd(Decimal::CENT), "$0.01");`
- [ ] Red: `cargo test --profile fast -p dx-core usd_formats_exact_amounts_once` · `cargo test --profile fast -p dx-core usd_text_fallback_keeps_currency_prefix` · `cargo test --profile fast -p dx-core agent_report_formats_cost_with_shared_usd` · `cargo test --profile fast -p dx-core credential_predicate_covers_exact_and_namespace_names` · `cargo test --profile fast -p dx-session chatgpt_usage_unavailable_never_fetches` · `cargo test --profile fast -p dx-session mcp_pass_env_rejects_synthetic_provider_token` · `cargo test --profile fast -p dx-session swarm_completion_post_formats_shared_usd` · `cargo test --profile fast -p dx-mcp mcp_config_refuses_synthetic_provider_token_in_pass_env` · `cargo test --profile fast -p dx-tui usage_panel_shows_unavailable_provider_and_local_totals` · `cargo test --profile fast -p dx-tui browser_command_removes_inherited_synthetic_credentials` · `cargo test --profile fast -p dx-tui swarm_header_uses_shared_usd_format` · `cargo test --profile fast -p dx-tools env_filter_isolates_synthetic_namespace_credentials`. Verify the missing behavior above.
- [ ] Define `format_usd` using positive comparison to `Decimal::CENT`, not float conversion. Update human-facing summaries including the generated completion post and budget text. Keep raw decimal inputs, JSON, checks and stored totals precise; keep partial suffix outside the formatter.
- [ ] Remove obsolete config reading, settings fields, dedicated usage client/token/account copies, subscription-fetch method, window type/export, route result arm, mocks and warnings. Keep normal ChatGPT authentication, account headers, model discovery and subscription error mapping.
- [ ] Add `dx_core::is_credential_variable(name: &str) -> bool` for the existing exact list plus `DX_CHATGPT_` names ending in `_TOKEN`. Use it for sandbox, config and tool checks; include matching inherited names in enumerated denial and cleanup, not just the static list. Replace any lost environment protection with namespace-based filtering at actual environment forwarding and redaction boundaries, including enumerated deny lists. Retain tests for existing unrelated secrets. Audit `rg -ni 'chatgpt_usage_token|subscription_limits|chatgpt_usage|dx_chatgpt::UsageWindow' crates README.md` — no obsolete references.
- [ ] Preserve `/usage` above the composer with two scopes, six sections and current keyboard/scroll behavior. Set unavailable wording once at presentation, not as a separate duplicate detail.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 03: Request ChatGPT summaries; trace the separate DeepSeek issue

**Files:** Modify/test `crates/dx-chatgpt/src/{request,response,lib}.rs`. Trace/test `crates/dx-openai/src/{stream,replay}.rs`, `crates/dx-core/src/agent.rs`, `crates/dx-session/src/{session/load,runtime/requests}.rs`, `crates/dx-tui/src/{state/streams,state/member,transcript}.rs`.

**Interface / dependency:** Preserve `request::body(&ProviderRequest) -> Result<Value, ProviderError>` and `ProviderEvent::ReasoningDelta(String)`; do not introduce a summary preference.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `chatgpt_reasoning_summary_matrix`: Assert JSON at `body["reasoning"]`: Default = `{"summary":"auto"}`, Off = `{"effort":"none"}`, Low = `{"effort":"low","summary":"auto"}`. Repeat for every existing explicit effort using its current wire mapping.
- [ ] Test `chatgpt_summary_once_dedupes_streamed_and_completed`: Loopback stream a split summary followed by the same completed item, a completed-only summary, and no summary. Expect one text sequence, one fallback sequence, and none. Keep assistant output separate.
- [ ] Test `openai_reasoning_trace_assembler_preserves_deltas`, `openai_reasoning_trace_replay_guard`, `journal_roundtrip_preserves_reasoning_trace_anchors`, `history_projection_preserves_reasoning_trace_entries`, `member_reasoning_trace_preserves_provider_text` and `member_reasoning_trace_ignores_empty_deltas`: Send synthetic OpenAI-compatible deltas with literal quote characters, empty strings, whitespace, split meaningful text and two equal thoughts on distinct messages. Compare provider event text, journal anchors and actual member display after replay.
  - Assertion example: `assert_eq!(default_body["reasoning"], serde_json::json!({"summary":"auto"}));`
- [ ] Red: `cargo test --profile fast -p dx-chatgpt chatgpt_reasoning_summary_matrix` · `cargo test --profile fast -p dx-chatgpt chatgpt_summary_once_dedupes_streamed_and_completed` · `cargo test --profile fast -p dx-openai openai_reasoning_trace_assembler_preserves_deltas` · `cargo test --profile fast -p dx-openai openai_reasoning_trace_replay_guard` · `cargo test --profile fast -p dx-session history_projection_preserves_reasoning_trace_entries` · `cargo test --profile fast -p dx-session journal_roundtrip_preserves_reasoning_trace_anchors` · `cargo test --profile fast -p dx-tui member_reasoning_trace_preserves_provider_text` · `cargo test --profile fast -p dx-tui member_reasoning_trace_ignores_empty_deltas`. Verify the missing behavior above.
- [ ] Change the three request branches and existing wire-body assertions (including tests expecting no Default reasoning). Off requests no summary. Do not retry a rejected provider request or alter other routes.
- [ ] Inspect the summary event decoder before adding fallback. For completed-only summary parts, match by item and summary index and emit only unstreamed text. Keep state local to the response; never display encrypted/internal reasoning.
- [ ] Reproduce `no-thoughts-head-empty.png` independently. Compare the first differing stage against known fixture bytes. Fix only an evidenced dx mutation, loss or duplicate; preserve provider-originated odd text. If not reproduced, record that and leave the provider path untouched. T07 covers shared ordering.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 04: Share floating panel chrome and attached rail colors

**Files:** Modify `crates/dx-tui/src/{ui,ui/tabs,ui/usage}.rs`; test `crates/dx-tui/tests/render.rs` and inline ui tests.

**Interface / dependency:** Extract `fn floating_panel(frame: &mut Frame<'_>, area: Rect, theme: &Theme, title: &str) -> Rect` returning the body below the header. Add `fn composer_tint(state: &AppState) -> Color` and pass its result to attached `panel_frame` callers.

**Reference:** [See popups](../specs/2026-12-24-transcript-and-tui.html#popups)

- [ ] Test `floating_picker_window_bounds_and_selection`: With 30 models, advance past row eight, filter to two, then resize to 30×7. Assert selected item remains visible, ≤8 body rows, no reserved empty models, search usable on both pickers, marker and current model distinct.
- [ ] Test `floating_rail_header_and_composer_tint`: Check title center and Esc do not overlap at 20, 40 and 80 columns. Compare edge cells with the composer in coding, plan and swarm; floating rail stays gray. Check usage and approvals still consume keys.
  - Assertion example: `assert_eq!(visible_model_names.len(), 8);`
- [ ] Red: `cargo test --profile fast -p dx-tui floating_picker_window_bounds_and_selection` · `cargo test --profile fast -p dx-tui floating_rail_header_and_composer_tint`. Verify the missing behavior above.
- [ ] Classify surfaces at `ui.rs` render sites: floating pickers including `?`, provider, resume, Model, Reasoning and credential forms vs composer-attached menus, completions, board, activity and usage. Never convert `/usage` into a popup.
- [ ] Clear floating rect, draw raised background and thick gray left rail, center title with equal side reserves, muted `esc` left. Recompute body after all margins. Prefer input and selection over decorative spacing on tiny screens. Remove generic bottom hints and their reserved rows only on redesigned floating panels.
- [ ] Cap model list capacity at eight rendered rows, not eight catalog entries if headings consume space. Use the same visible range for drawing, navigation and later mouse hit testing. Keep search in Reasoning and Model, exact titles, and any actionable unsupported-state explanation.
- [ ] Use composer mode tint (swarm overrides plan and coding) across attached rails, details and confirmations. Preserve `ui/tabs.rs::strip` gray backgrounds and one-cell padding. Compare [composer](../specs/2026-12-24-transcript-and-tui.html#composer) and [usage](../specs/2026-12-24-transcript-and-tui.html#usage); active text is bold accent on `theme.element`, inactive dim on `theme.raised`.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 05: Simplify login and isolate asynchronous browser attempts

**Files:** Modify `crates/dx-tui/src/{ui,state/login,run/modals,run/commands,bridge,session}.rs`, `crates/dx-session/src/runtime/{actor,auth,subscriptions,handle}.rs`; test inline modals/session/runtime tests and `crates/dx-tui/tests/render.rs`.

**Interface / dependency:** Use T04 chrome. Add `LoginOrigin::{Direct, Picker}` and an attempt generation (`u64`) to the login state and URL publication. Keep the saved provider selection/filter separately, never credential bytes.

**Reference:** [See login](../specs/2026-12-24-transcript-and-tui.html#login)

- [ ] Test `login_origins_restore_picker_or_close_direct` and `login_paths_litellm_stages_and_enter_validation`: Exercise direct and picker launches of ChatGPT, API key and both LiteLLM stages. Esc restores the picker with selection/filter or closes direct login. No transcript cancellation; draft intact. Enter still validates and submits masked input.
- [ ] Test `stale_login_update_opens_only_current_attempt_once`, `stale_login_opener_failure_keeps_url_and_ctrl_o_retry`, `stale_login_session_reset_clears_form_and_picker`, `login_attempt_generation_survives_cancel_and_restart`, `login_state_clears_on_session_reset_and_shutdown` and `login_error_warning_suppresses_only_typed_cancellation`: With fake opener start A, cancel, start B, deliver A then B twice. Repeat with A and B updates coalesced before the watch consumer runs. Only B auto-opens once. Simulate opener failure: URL and Ctrl+O remain, retry opens B once, no warning. Verify a real credential failure is not suppressed.
- [ ] Test `login_layout_uses_provider_names_only_and_labels_above_fields` and `login_layout_wraps_and_scrolls_long_chatgpt_url`: Names only in list; labels above fields; wrap long synthetic URL on narrow screen and access all characters without losing callback input. No secret in Debug, history or transcript.
  - Assertion example: `assert_eq!(opened_urls, [url_b.clone(), url_b]);`
- [ ] Red: `cargo test --profile fast -p dx-tui login_origins_restore_picker_or_close_direct` · `cargo test --profile fast -p dx-tui login_paths_litellm_stages_and_enter_validation` · `cargo test --profile fast -p dx-tui stale_login_update_opens_only_current_attempt_once` · `cargo test --profile fast -p dx-tui stale_login_opener_failure_keeps_url_and_ctrl_o_retry` · `cargo test --profile fast -p dx-tui stale_login_session_reset_clears_form_and_picker` · `cargo test --profile fast -p dx-tui login_layout_uses_provider_names_only_and_labels_above_fields` · `cargo test --profile fast -p dx-tui login_layout_wraps_and_scrolls_long_chatgpt_url` · `cargo test --profile fast -p dx-session login_error_warning_suppresses_only_typed_cancellation` · `cargo test --profile fast -p dx-session login_attempt_generation_survives_cancel_and_restart` · `cargo test --profile fast -p dx-session login_state_clears_on_session_reset_and_shutdown`. Verify the missing behavior above.
- [ ] Route both entry points through one origin-aware initializer. Separate picker snapshot, form stage and secret storage. Use the provider name alone as form title, mask callback input and place labels above fields. Remove status/env/SSH/Enter notices and sign-in suffixes; retain typed URL validation, real errors and key masking.
- [ ] Tag start/link/cancel/result with session and attempt identity before publication. Consume the first matching ready URL at the adapter, not during draw. Spawn the existing trusted opener once, silence launch failure, and keep explicit Ctrl+O retry. Inject a fake in tests. No auto-open on duplicate watches.
- [ ] Cancel the matching attempt, discard its secret fields and invalidate generation before restoring the origin. Ignore its late publications. Suppress typed cancellation only. Reserve bottom `ctrl+o open browser`; make wrapped URL independently scrollable if content exceeds the body.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 06: Separate interruption from member failure

**Files:** Modify `crates/dx-core/src/{agent,event}.rs`, `crates/dx-session/src/{children,child_journal,runtime/actor,runtime/stream,runtime/requests}.rs`, `crates/dx-tui/src/{state,state/member,state/agents,transcript}.rs`.

**Interface / dependency:** Use `TurnFinishReason::Cancelled` for interruption. Add a display-only member failure record keyed by agent and turn with safe message and event position, and `HistoryRole::Error`. Keep failed tool status distinct.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `agent_cancel_wait_keeps_partial_progress_and_cancelled_reason`, `member_cancel_wait_keeps_partial_work_and_cancelled_reason` and `child_cancel_wait_retains_cancelled_state`: Cancel a blocked mock model, then interrupt a tool with partial progress. Assert terminal reason Cancelled and retained partial work, no synthetic Error or cancellation text. Genuine error containing the word cancelled still appears.
- [ ] Test `tui_member_failure_delivery_shows_once`, `session_member_failure_delivery`, `member_failure_rendering_gap_and_detail`, `member_failure_merge_respects_bounds`, `member_failure_diagnostic_sanitization`, `member_failure_stream_and_journal_are_sanitized`, `member_history_failure_projection_and_fallback` and `member_read_failure_stores_fallback_without_raw_bytes`: Fail before first token, after a tool, during history read and with member closed. Each reopened member shows its safe detail once and root one short reason. Render exactly one empty row between group and failure, collapsed and expanded.
  - Assertion example: `assert_eq!(failure_row - last_tool_row, 2);`
- [ ] Red: `cargo test --profile fast -p dx-core agent_cancel_wait_keeps_partial_progress_and_cancelled_reason` · `cargo test --profile fast -p dx-session child_cancel_wait_retains_cancelled_state` · `cargo test --profile fast -p dx-session session_member_failure_delivery` · `cargo test --profile fast -p dx-session member_failure_diagnostic_sanitization` · `cargo test --profile fast -p dx-session member_failure_stream_and_journal_are_sanitized` · `cargo test --profile fast -p dx-session member_history_failure_projection_and_fallback` · `cargo test --profile fast -p dx-session member_read_failure_stores_fallback_without_raw_bytes` · `cargo test --profile fast -p dx-tui member_cancel_wait_keeps_partial_work_and_cancelled_reason` · `cargo test --profile fast -p dx-tui tui_member_failure_delivery_shows_once` · `cargo test --profile fast -p dx-tui member_failure_merge_respects_bounds` · `cargo test --profile fast -p dx-tui member_failure_rendering_gap_and_detail`. Verify the missing behavior above.
- [ ] Trace all waits and `AgentError::Cancelled` exits. Remove the explicit waiting-for-model error send; keep tracker finalization, terminal reason, journal integrity and cancellation propagation. Do not blanket-hide Indeterminate results.
- [ ] Trace exceptional and ordinary member emitters to a single terminal failure identity. Carry a safe bounded diagnostic to open views and history outside model conversation, including bootstrap failures. Use a display-only journal record when a journal exists, and a session-scoped fallback when it does not. Do not copy raw provider bodies or duplicate a live error on finish.
- [ ] Render a separate root reason for the member, not a failed spawn unless admission failed. Use segment gap logic, not an empty entry. Bind failure to the original agent, not the current selection.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 07: Reconcile snapshots and live streams by identity

**Files:** Modify `crates/dx-core/src/{event,journal,agent}.rs`, `crates/dx-session/src/{child_journal,session/load,runtime/requests,runtime/actor,runtime/stream}.rs`, `crates/dx-tui/src/{bridge,session,state,state/member,state/tools,state/streams}.rs`.

**Interface / dependency:** Add `ViewKey { epoch: u64, agent: Option<String> }` in TUI state (None = root). Carry open-request generation and ordered occurrence IDs in member history replies and pending events. Use `HistoryEntry` for display, not a serialized UI object.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `member_live_and_restored_history_order_preserved` and `history_projection_orders_calls_by_dispatch_not_completion`: Dispatch A and B; complete B before A; insert a visible thought, message and C. Open during A and deliver A during load. Compare ordered live, restored and reopened rows, not completion order. Answered B must not move ahead of A.
- [ ] Test `member_overlap_rejects_stale_and_merges_occurrences_once`, `history_projection_overlap_isolates_member_scopes` and `publisher_overlap_scopes_reused_call_ids_across_views`: Gate a member read, start A→B→A, release the oldest A last. Reuse the same provider call ID in B and in a new turn of A, with distinct outputs; assert all three bind only within their own scopes. Use identical summary text twice, a partial reasoning prefix, overlapping progress, an already journaled result and a newer error. Expect each occurrence exactly once in order; usage and board delivery counted once.
  - Assertion example: `assert_eq!(replayed_call_ids, ["A", "B", "C"]);`
- [ ] Red: `cargo test --profile fast -p dx-session history_projection_orders_calls_by_dispatch_not_completion` · `cargo test --profile fast -p dx-session history_projection_overlap_isolates_member_scopes` · `cargo test --profile fast -p dx-session publisher_overlap_scopes_reused_call_ids_across_views` · `cargo test --profile fast -p dx-session member_history_replies_carry_epoch_and_generation_for_a_b_a` · `cargo test --profile fast -p dx-tui member_live_and_restored_history_order_preserved` · `cargo test --profile fast -p dx-tui member_overlap_rejects_stale_and_merges_occurrences_once`. Verify the missing behavior above.
- [ ] Capture ordered traces before touching layout: request/turn identity, message index, parent/call ID, dispatch ordinal, reasoning occurrence and buffered range. Use synthetic fixtures only. Compare `history_entries_with_audit`, `apply_member_history`, `rebuild_segments`.
- [ ] Build a result lookup by scoped call identity. Walk assistant dispatches in order, occupying each call slot once with its matching result or a running placeholder. Emit unmatched historical results once where known, keep nested audit under its parent. Anchor reasoning before its owning message; never sort calls by finish time.
- [ ] Publish a consistent snapshot boundary from the journal/event producer. Identify committed messages and reasoning by turn plus occurrence, stream fragments by occurrence and byte range, calls by scoped ID. The boundary must describe records actually covered, not a counter sampled after I/O. Preserve progress beyond a dispatch-only snapshot. For a live prefix, replay only uncovered suffix bytes at UTF-8 boundaries.
- [ ] Reject responses with stale epoch, agent or open generation. Replace running/answered partition and text-only dedup in `state/member.rs` with an ordered merge. Reuse shared history conversion and the live call update path. Preserve post IDs, deliveries, request usage, trailing reasoning and partial streams when an agent was not visible.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 08: Restore navigation and per-view scroll

**Files:** Modify `crates/dx-tui/src/{state,state/transcript,state/member,state/agents,run/keys,transcript,board,activity}.rs`.

**Interface / dependency:** Consume T07 ViewKey. Store `ViewMemory { anchor: Option<(RowKey, usize)>, follow: bool, open: HashSet<RowKey>, expand_all: bool, focus: Option<RowKey> }` per key and a stack of previous ViewKeys. `AppState::active_transcript[_mut]` stays the accessor. Define `RowKey` here in `state/transcript.rs` with message and call variants (extend in T11); derive Clone, Debug, Eq, PartialEq and Hash for keys. Anchor = stable row identity plus offset and follow flag, never just y.

**Reference:** [See composer](../specs/2026-12-24-transcript-and-tui.html#composer)

- [ ] Test `view_return_path_restores_draft_and_location`: Root → A → B → Esc → A → Esc → root restores the original draft and per-view location. Remove A while on B; Esc skips it. A session switch drops all stale view state.
- [ ] Test `view_scroll_restore_per_view`: Scroll up in A, follow tail in B, append output to both and resize. Return to A at the same logical text, B at latest. Ensure background root output never moves A.
  - Assertion example: `assert_eq!(back_destinations, ["A", "root"]);`
- [ ] Red: `cargo test --profile fast -p dx-tui view_return_path_restores_draft_and_location` · `cargo test --profile fast -p dx-tui view_scroll_restore_per_view`. Verify the missing behavior above.
- [ ] Save memory on leaving a view. Push only successful destination changes, never self-links or stale opens. On Esc honor modal, selection, focus and draft handling before popping the previous valid view. Don't re-push during back navigation.
- [ ] Restore after matching history is installed and layout measured. Retain the nearest visible ancestor on fold. Preserve bounded existing data stores; cache lightweight UI state, not cloned conversations. Clear on epoch change and prune removed members.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 09: Attach safe file and command facts to calls

**Files:** Modify `crates/dx-tools/src/{read,write,edit,patch}.rs`, `crates/dx-core/src/{tool,event,agent}.rs`, `crates/dx-session/src/{runtime/requests,child_journal,session/load}.rs`, `crates/dx-tui/src/{state,state/tools,state/member}.rs`.

**Interface / dependency:** Add typed optional display metadata alongside tool output/result and history: affected paths, actual first/last returned line, written logical lines and per-file addition/deletion counts. Pass working-directory identity per execution view. Do not add these fields to model-facing text or provider bodies.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `tool_line_facts_from_actual_output`: Read through EOF, one line, empty file, CRLF, no final newline, bounded output and image. Verify actual returned ranges including `:1-342` and `:120-184`; no invented `:1-0`. Write a three-line file with and without trailing newline, edit +12/−4, patch two paths.
- [ ] Test `tool_path_identity_and_relative_display`: Read a path by equivalent relative and absolute spellings in one worktree, then a different member worktree. Ensure per-view relative names, ~/ fallback, external absolute fallback and correct identity after restore.
  - Assertion example: `assert_eq!((first_line, last_line), (120, 184));`
- [ ] Red: `cargo test --profile fast -p dx-tools tool_line_facts_from_actual_output` · `cargo test --profile fast -p dx-tools tool_path_identity_and_relative_display` · `cargo test --profile fast -p dx-session file_facts_survive_history_projection_and_legacy_defaults` · `cargo test --profile fast -p dx-tui root_live_and_restored_facts_and_special_call_ids` · `cargo test --profile fast -p dx-tui member_replay_preserves_path_facts_and_identity`. Verify the missing behavior above.
- [ ] Produce facts where bytes/line counts are known (not from pretty-printed previews or current disk contents). Count only represented read lines. Use actual edit deltas, not plus/minus characters in code. Keep missing facts optional, including on failure.
- [ ] Preserve facts on live completion and display replay through existing result serialization where safe, with defaults on absent metadata. Exclude secrets, full filesystem snapshots, unbounded extra output and absolute private roots from new journal fields. Keep safe relative paths and existing authorized data only.
- [ ] Retain raw safe command and display arguments until render; remove premature fixed 60-character elision in `tool_title` for details. Keep tool IDs for special cards that currently lose them in `call_card`.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 10: Project consecutive calls into one summary

**Files:** Create `crates/dx-tui/src/transcript/groups.rs`; modify `crates/dx-tui/src/{transcript,state/transcript,state/tools,state/member}.rs`.

**Interface / dependency:** Consume T07–09. Define `CallKey` (view, turn, parent, dispatch ID), `GroupKey` (first CallKey), `ActionKind`, `ToolGroup` and `ToolGroup::summary(&self, width: usize) -> Line<'static>`. Keep group memberships as handles, not copied output.

**Reference:** [See live](../specs/2026-12-24-transcript-and-tui.html#live)

- [ ] Test `tool_groups_summary_by_action_kind`: Command→read→command→write gives `Ran 2 commands, read 1 file, wrote 1 file`. Read two ranges of same file, one of another → `Read 2 files`, three children. Cover distinct edits/writes, agent batches, tasks, posts, actual search tools, MCP and codemode. Shell rg stays a command.
- [ ] Test `tool_group_live_progress_and_status`: First active: `Running cargo check`; after two completions during third: spinner and `Ran 2 commands`; after third fails: cross and `Ran 3 commands`. Early failure followed by successes stays failed. Interruption preserves completed counts and neutral aborted child.
- [ ] Test `tool_group_boundaries_and_overflow`: Visible Thought, message, delivered post, standalone error and turn boundary split groups. Fully hidden reasoning does not. Narrow summary ends `+2 more` for two hidden kinds, not two omitted calls.
  - Assertion example: `assert_eq!(mixed_summary, "✓ Ran 2 commands, read 1 file, wrote 1 file");`
- [ ] Red: `cargo test --profile fast -p dx-tui tool_groups_summary_by_action_kind` · `cargo test --profile fast -p dx-tui tool_group_live_progress_and_status` · `cargo test --profile fast -p dx-tui tool_group_boundaries_and_overflow`. Verify the missing behavior above.
- [ ] Insert grouping after dispatch ordering and visibility resolution, before segment indexing. Combine adjacent eligible top-level tool slots only within one turn. Exclude user skill invocations, delivery cards and standalone errors. Preserve existing turn boundaries even where no visible text separates calls.
- [ ] Maintain first-seen action order, counts of settled attempts, distinct paths per action, active count and any-failure flag. Use `Made 2 MCP calls` → `Called server.tool`, `Ran 1 script`, `Spawned 3 agents`, `Searched 3 times` → `Searched "pattern" in src/` only for real search tools, and `Called <name> N times` for unknown tools. Model-invoked skills remain ordinary tool calls. Count one script regardless of children; generic MCP calls use `dx_core::mcp_name::split_model_name`, no vendor table. Batch launches count individual agents.
- [ ] Prioritize spinner while any run is active, then cross on genuine failure, else tick. Only glyph gets status color (blue spinner, green tick, red cross). With no completions show live action; a wholly interrupted group becomes neutral. Fit whole phrases with overflow suffix using cell width. Never duplicate a live action above its group.
- [ ] Update only affected group on progress/result. Recompute affected boundaries on visibility changes, not every frame. Preserve copy, rewind, image and segment mappings.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 11: Render expandable details and safe streamed output

**Files:** Create `crates/dx-tui/src/transcript/{details,ansi}.rs`; modify `crates/dx-tui/src/{transcript,markdown,state/tools,state/transcript}.rs`.

**Interface / dependency:** Extend T08 `RowKey` with variants for group, call, source, nested call, agent target and skill occurrence. `ViewMemory` owns a set of open keys plus expand-all override. Use existing `markdown::highlight_preview` and `ToolRuns::record_progress`.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `detail_single_call_expands_into_multi_call_list`: Open one running command directly; receive output, finish and append a second call. The first call stays open, in place, command appears once. Two reads of the same path still reveal two rows. Resize while open and while expand-all is active. Clear the override after a third call arrives: first child stays open, other two return to closed.
- [ ] Test `detail_rows_and_wrapping`: Single click on `Ran 1 command` opens details. Multiple calls show chronological rows `Ran …`, `Read src/ui.rs:120-184`, `Edited … +12 −4`, `Wrote … +86`. Command times only. Verify full wrapped long and multiline command after expansion and last line beyond 20 retained lines.
- [ ] Test `detail_safe_ansi_color_parsing`: Feed split SGR, reset, invalid CSI, OSC clipboard, DCS, carriage returns and CJK across progress chunks. Assert useful text and color spans, no executable controls and no doubled output on final replacement. Verify script source and nested failure access.
  - Assertion example: `assert_eq!(expanded_text.matches("cargo check").count(), 1);`
- [ ] Red: `cargo test --profile fast -p dx-tui detail_single_call_expands_into_multi_call_list` · `cargo test --profile fast -p dx-tui detail_rows_and_wrapping` · `cargo test --profile fast -p dx-tui detail_safe_ansi_color_parsing`. Verify the missing behavior above.
- [ ] One actual call toggles direct details. For multiple calls toggle list first, then each child. Carry a direct-open key into the multi-call layout. Group close retains child flags. Keep click target geometry separate from decoration.
- [ ] Use a common two-cell icon gutter. Preserve command prefix and elapsed suffix on one line until expanded, then wrap the entire command. Show elapsed seconds while active, real final time only if known. File rows clip from the left preserving basename and range. Show complete paths and all safely retained text and images inside muted, left-edged details.
- [ ] Replace blanket shell color stripping in `clean_shell_output` with bounded incremental parsing of SGR into Ratatui spans. Drop non-color control sequences, including split OSC/DCS. Never pass raw escapes to the terminal or clipboard. Invalidate parsed state on reset, replacement or upstream truncation. Preserve upstream size and truncation contracts.
- [ ] Reuse syntect preview highlighting for supported file content and JavaScript. Show independently foldable `Script · JavaScript · N lines` before ordered nested calls and final result. Cache expensive layouts by content revision, width and theme; do not highlight hidden bodies or reparse them on timer ticks.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 12: Wire mouse, F2 and Ctrl+O

**Files:** Modify `crates/dx-tui/src/{run/mouse,run/keys,run/modals,state/transcript,transcript,ui}.rs`.

**Interface / dependency:** T08 view memory + T11 RowKey. Publish clipped hit rectangles tagged by view and layout revision. Use `AppState::activate_row(&mut self, key: RowKey, commands: &crate::bridge::TuiCommandSender)` for folding and routing member targets to `show_member`.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `click_focus_toggles_rows_and_routes_mentions`: Press/release without drag on clipped summary, individual call, source and @name. Confirm expansion or correct member, no action on drag, stale frame or background. Preserve double-click word selection and copy.
- [ ] Test `focus_keys_navigate_toggle_and_exit_cleanly`: F2 selects last visible group, Up/Down traverse visible actions, Enter toggles, Esc returns to untouched draft. Test folded parent, disappearing target, empty view, popup priority and history navigation outside focus.
- [ ] Test `expand_all_override_restores_individual_open_rows`: Individually open one child, Ctrl+O, append a group, switch agents and return, Ctrl+O again. Only original individual choices remain. Login Ctrl+O opens browser; reasoning unchanged.
  - Assertion example: `assert_eq!(restored_open_rows, individually_open_rows);`
- [ ] Red: `cargo test --profile fast -p dx-tui click_focus_toggles_rows_and_routes_mentions` · `cargo test --profile fast -p dx-tui focus_keys_navigate_toggle_and_exit_cleanly` · `cargo test --profile fast -p dx-tui expand_all_override_restores_individual_open_rows`. Verify the missing behavior above.
- [ ] Publish interactive rows from actual layout, not inferred strings. Resolve @name ahead of parent action. Capture press identity and revision, suppress click after drag/selection, and preserve existing mouse copy semantics.
- [ ] Handle F2 after overlays and before editor routing. Focus nearest bottom visible group or containing ancestor, traverse ordered visible actions, keep focus on screen and restore prior follow mode on exit. Give the focus hint only while active.
- [ ] Replace destructive expansion toggling with an overlay per active transcript; newly arriving rows inherit overlay. Restore saved choices when cleared, including future skill rows in T17. Use the same row action for keyboard and mouse.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 13: Unify member footer and composer chrome

**Files:** Modify `crates/dx-session/src/{children,runtime/subscriptions,runtime/actor}.rs`, `crates/dx-tui/src/{bridge,state/member,state/mention,state/agents,ui,run/keys,activity,board}.rs`; test `crates/dx-tui/tests/render.rs`.

**Interface / dependency:** T02 money, T04 tint, T08 view key. Add `context_limit: Option<u64>` normalized from the member's actual route/model to member view data. `fn active_context_limit(state: &AppState) -> Option<u64>` never falls back to root for members.

**Reference:** [See composer](../specs/2026-12-24-transcript-and-tui.html#composer)

- [ ] Test `member_footer_uses_member_limits_and_totals` and `member_context_limit_respects_model_revision`: Use different root/member model limits and totals: 8k of 400k → 2.0% for member. Unknown member limit must not borrow root percentage. Compare cache, input, output, partial cost and compact-width fallbacks before/after switching.
- [ ] Test `member_destination_prefix_and_suggestion_alignment`: Selected @ui has no arrow; input, wrapping, paste and suggestion alignment work with non-ASCII names. Both swarm modes purple. Verify idle/busy/member footer hints and Down priority against suggestions and history.
  - Assertion example: `assert!(member_footer.contains("2.0%"));`
- [ ] Red: `cargo test --profile fast -p dx-tui member_footer_uses_member_limits_and_totals` · `cargo test --profile fast -p dx-tui member_context_limit_respects_model_revision` · `cargo test --profile fast -p dx-tui member_destination_prefix_and_suggestion_alignment` · `cargo test --profile fast -p dx-session member_child_profile_context_limit` · `cargo test --profile fast -p dx-session member_snapshot_publishes_limit_with_its_model` · `cargo test --profile fast -p dx-session member_snapshot_context_limit_updates_with_model` · `cargo test --profile fast -p dx-session stale_member_model_snapshot_publishes_no_limit`. Verify the missing behavior above.
- [ ] Transport limit with the matching agent/model revision. Reuse `active_usage()` and shared `usage_summary`; replace the early member exclusion in `context_percent` and `context_window` with measured limits. Do not invent missing costs or context.
- [ ] Remove roster/status rows, swarm line and separate viewing banner including allocated blank space; keep real turn progress. Render prefix `@name ` outside draft and derive cursor, paste, completion and hit offsets from the same measured width. Set purple `Swarm (coding)` or `Swarm (plan)` on both views.
- [ ] Idle left path plus `↓ subagents`, busy `esc interrupt · ↓ subagents`, member `esc back · ↓ subagents`. Show navigation only when applicable. Down opens board in swarm else agents, below modal/completion/editor priority. Preserve rewind hints.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 14: Remove human-facing swarm names

**Files:** Modify `crates/dx-tui/src/{board,state/swarm,state,ui}.rs`, `crates/dx-session/src/{spawner,swarm_hub}.rs`, `crates/dx-headless/src/output.rs` and affected renderer tests.

**Interface / dependency:** Consume T02 `format_usd`; keep `SwarmView` and protocol identity for routing. Never regex-rewrite conversation text.

**Reference:** [See usage](../specs/2026-12-24-transcript-and-tui.html#usage)

- [ ] Test `session_swarm_reports_omit_generated_name`, `tui_reports_omit_generated_swarm_name`, `resumed_swarm_history_omits_generated_name` and `headless_reports_omit_generated_swarm_name`: A generated completion, header and budget notice show status and `$2.18 of $5.00` without the sample swarm name. A user post and actual branch containing that name survive. Verify structured event keeps its identifier.
  - Assertion example: `assert!(completion.contains("$2.18 of $5.00"));`
- [ ] Red: `cargo test --profile fast -p dx-session session_swarm_reports_omit_generated_name` · `cargo test --profile fast -p dx-tui tui_reports_omit_generated_swarm_name` · `cargo test --profile fast -p dx-tui resumed_swarm_history_omits_generated_name` · `cargo test --profile fast -p dx-headless headless_reports_omit_generated_swarm_name`. Verify the missing behavior above.
- [ ] Trace all generated labels with `rg -n 'swarm.*(name|finished|started|budget)' crates`. Remove name interpolation only in human presentation, including root completion report seen in `usd-formatting.png`. Preserve model coordination, board addressing, integration paths and machine output.
- [ ] Check narrow header and final completion render. Preserve member handles, count, status, budget and actual branch information.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 15: Centralize command grammar and block invalid submissions

**Files:** Modify `crates/dx-tui/src/{commands,run/commands,run/keys,state/completion,state/sessions,state/processes,ui}.rs`, `crates/dx-session/src/swarm.rs`, `README.md`.

**Interface / dependency:** Derive Debug, Clone, PartialEq and Eq for `CommandDecision`. Add `CommandDecision::{Run(String), Prefill(String), Invalid { range: std::ops::Range<usize>, hint: String }}` and `fn resolve_command(state: &AppState, input: &str, selected: Option<&Completion>) -> CommandDecision` in TUI commands. Range is UTF-8 byte offsets, convert to display cells only at render.

**Reference:** [See commands](../specs/2026-12-24-transcript-and-tui.html#commands)

- [ ] Test `command_registry_arity_matches_handlers`: Table all registry entries against handler grammar. `/mo` plus highlighted model → Run(`/model`); `/btw` → Prefill(`/btw `); `/logout` and `/attach` require input. `/resume` and `/login` run. `/swarm` prefills inactive, opens board active. `/swarm budget` requires an amount.
- [ ] Test `rejected_commands_preserve_editor_state` and `inline_validation_colors_only_invalid_token`: Unknown, removed, unsupported argument and extra argument forms leave text, selection, images and history intact. No outgoing prompt, slash command, steer or queue event. Matching prefix neutral; only invalid token red, missing argument explained on Enter.
  - Assertion example: `assert_eq!(inactive_swarm, CommandDecision::Prefill("/swarm ".into()));`
- [ ] Red: `cargo test --profile fast -p dx-tui command_registry_arity_matches_handlers` · `cargo test --profile fast -p dx-tui rejected_commands_preserve_editor_state` · `cargo test --profile fast -p dx-tui inline_validation_colors_only_invalid_token`. Verify the missing behavior above.
- [ ] Replace `requires_prefix` special cases with one registry grammar shared by parser, suggestions, palette, usage and submit paths. Correct `/resume [session-id]`; remove `/sessions` report/registration and `/process` arguments. Keep session fetching and process tools. Preserve `/swarm` task-rest grammar and aliases. For free-text arguments validate structure, not the contents as command names.
- [ ] Classify edited text without side effects. Exact valid command wins over an implicit match. Explicitly selected visible command/structured argument wins on activation. Do not silently substitute fuzzy matches for unrelated invalid names. Dismissed and still-loading suggestions cannot dispatch. Convert errors to local hints before consuming the editor or committing history.
- [ ] Route Enter and Ctrl+Q validation before submission. Never dispatch a management command as a prompt through the queue. Preserve the existing editor behavior for noncommands. Update stale help, tests and docs with their owning task.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 16: Unify palette, mouse and suggestion activation

**Files:** Modify `crates/dx-tui/src/{commands,run/keys,run/modals,run/mouse,run/commands,state/completion,ui}.rs`.

**Interface / dependency:** Consume T15 `resolve_command`. Add `fn activate_command(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, decision: CommandDecision)` in run/commands.rs. Use a typed row identity for visible results, not filtered index alone.

**Reference:** [See commands](../specs/2026-12-24-transcript-and-tui.html#commands)

- [ ] Test `palette_click_dispatches_visible_row_once`, `palette_overlay_blocks_transcript_click`, `palette_press_dismiss_release_dispatches_nothing` and `drag_release_over_completion_popup_copies_selection`: Filter and scroll `?`; click a visible `/model` row opens its picker once, `/attach` inserts `/attach ` with cursor at end. Click blank area, drag and stale click dispatch nothing. Keyboard Enter yields identical results.
- [ ] Test `partial_enter_completes_selected_suggestion_once`, `prefill_recovery_for_abandoned_commands` and `session_switch_drops_displaced_prefill_draft`: Move selection, hit Enter on `/mo`, choose `/login ch`, dismiss and press Enter again. Tab only fills. Confirm optional arguments and multiword `/btw` questions are not replaced, original draft is recoverable and mentions still work.
  - Assertion example: `assert_eq!(submitted, ["/login chatgpt"]);`
- [ ] Red: `cargo test --profile fast -p dx-tui palette_click_dispatches_visible_row_once` · `cargo test --profile fast -p dx-tui palette_overlay_blocks_transcript_click` · `cargo test --profile fast -p dx-tui palette_press_dismiss_release_dispatches_nothing` · `cargo test --profile fast -p dx-tui drag_release_over_completion_popup_copies_selection` · `cargo test --profile fast -p dx-tui partial_enter_completes_selected_suggestion_once` · `cargo test --profile fast -p dx-tui prefill_recovery_for_abandoned_commands` · `cargo test --profile fast -p dx-tui session_switch_drops_displaced_prefill_draft`. Verify the missing behavior above.
- [ ] Share the same window and actual row rectangles between palette rendering, navigation and click targets. Treat popup clicks before transcript selection. Guard against changed filter/list/session between press and release.
- [ ] Have `handle_palette_key`, palette mouse confirmation and the slash branch of `handle_key` use the shared decision/action. Close only the owning overlay before opening the next. Consume the key exactly once. Prefill saves the displaced editor including cursor/attachments; restore it on abandonment, never paste it into a credential field.
- [ ] Keep Tab, Esc dismissal, arrow selection, normal prompt Enter and completion visibility precedence. Test `/resume` refresh still works after report deletion.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 17: Install dynamic skill commands and start idle turns

**Files:** Modify `crates/dx-tui/src/{commands,state/discovery,state/turn,state/tools,state,bridge,session,run/commands,transcript}.rs`, `crates/dx-session/src/{runtime/actor,runtime/requests,runtime/stream,runtime/handle,session,session/load}.rs`, `crates/dx-core/src/{event,message}.rs`, `README.md`.

**Interface / dependency:** T11–12 row actions and T15–16 command decisions. Define `dx_core::event::SkillInvocation { name: String, value: Option<String> }` and display label `/skill:<name>` plus optional value. Carry typed invocation occurrence metadata separately from formatted prompt. Reuse `SkillCatalog::load` and `dx_tools::skill::format_skill`.

**Reference:** [See commands](../specs/2026-12-24-transcript-and-tui.html#commands)

- [ ] Test `skill_palette_and_suggestions_use_installed_names`, `stale_palette_skill_row_is_rejected`, `palette_skill_selection_survives_catalog_refresh`, `removed_palette_skill_blocks_activation`, `palette_skill_click_activates_invocation`, `deferred_skill_replay_resolves_once_catalog_arrives`, `deferred_skill_replay_preserves_cursor_only_edits` and `cleared_skill_completion_renders_unselected_and_arrows_advance`: Palette and suggestions expose installed names individually. `/skill` and `/skill:` use first visible suggestion on Enter, invalid if none; old `/skill review` blocked. Accept optional value only for compatible skills. A stale catalog refresh cannot change the chosen skill.
- [ ] Test `session_idle_skill_sends_one_request_and_occurrence`, `tui_idle_skill_expands_invocation_not_reasoning`, `session_idle_skill_preserves_truncation_metadata`, `session_idle_skill_without_model_refuses_locally` and `tui_skill_without_model_refuses_locally`: With and without a value assert exactly one model request, one formatted prompt, one compact user invocation and expandable instructions after resume. Fake user text beginning with `<skill` is not executed. No turn on failed load. Ctrl+O expands skill but not reasoning.
  - Assertion example: `assert_eq!(delivered_labels, ["/skill:review"]);`
- [ ] Red: `cargo test --profile fast -p dx-tui skill_palette_and_suggestions_use_installed_names` · `cargo test --profile fast -p dx-tui tui_idle_skill_expands_invocation_not_reasoning` · `cargo test --profile fast -p dx-tui stale_palette_skill_row_is_rejected` · `cargo test --profile fast -p dx-tui palette_skill_selection_survives_catalog_refresh` · `cargo test --profile fast -p dx-tui deferred_skill_replay_resolves_once_catalog_arrives` · `cargo test --profile fast -p dx-tui tui_skill_without_model_refuses_locally` · `cargo test --profile fast -p dx-session session_idle_skill_sends_one_request_and_occurrence` · `cargo test --profile fast -p dx-session session_idle_skill_preserves_truncation_metadata` · `cargo test --profile fast -p dx-session session_idle_skill_without_model_refuses_locally`. Verify the missing behavior above.
- [ ] Replace static-only palette iteration with owned rows for installed skills. Keep ordinary aliases and command categorization. Scope snapshot requests to target and generation; reject stale names. Remove old listing and error text pointing at bare `/skill`. Update README and usage hints.
- [ ] Use typed activation, never dispatch raw `/skill:` to the model. In `activate_skill_command` reserve room for pending turn even without a value. Schedule one idle turn after a successful prompt commit. Preserve truncation warnings and discovery waits. Inspect `run_pending_skill_turn` and both actor loops for double scheduling.
- [ ] Make `SessionTransition::SkillLoaded`, history and TUI display a user invocation with matching occurrence ID, safe retained content and truncation metadata, not a tool grouped with other actions. Keep journal metadata outside wire message content. Do not infer invocation intent from user-provided XML. Update tests formerly asserting a skill tool card.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 18: Steer or queue skills safely on root

**Files:** Modify `crates/dx-tui/src/{run/keys,run/commands,state/turn,state/queue,bridge,session}.rs`, `crates/dx-session/src/{runtime/actor,runtime/handle,driver/queue,session,session/load}.rs`, `crates/dx-core/src/{agent,event}.rs`.

**Interface / dependency:** T17 invocation. Add `SkillDelivery::{Enter, FollowUp}` in `dx-session/src/runtime/handle.rs` and re-export through `runtime/mod.rs`. Replace the handle method with `pub async fn activate_skill(&self, invocation: SkillInvocation, delivery: SkillDelivery) -> Result<(), SessionError>`. Extend existing `SteerInput` and `QueuedInput` with optional skill identity/label metadata. Keep queue ID and authoritative prepared message separate from visible invocation.

**Reference:** [See commands](../specs/2026-12-24-transcript-and-tui.html#commands)

- [ ] Test `session_busy_steer_delivers_ordered_once_and_queues_cutover`, `session_skill_occurrences_unique_across_idle_steer_queue_restore`, `tui_busy_skill_dispatch_uses_skill_delivery` and `pending_skill_admissions_serialize_delivery`: Block the mock model mid-step. Send text, skill without value, skill with value, text. Release and assert ordered once-only delivery at the steering boundary, no second turn or duplicate prompt. Repeat at idle cutover and with a rejected admission.
- [ ] Test `session_queued_skill_restores_binding_and_rejects_changed_document` and `tui_queued_skill_preserves_invocation`: Ctrl+Q adds one separate follow-up. Pending UI and dequeue expose the invocation. Exercise pause, cancellation, resume, changed on-disk skill and journal replay. No silent substitution or execution of a different document.
  - Assertion example: `assert_eq!(steer_labels, ["before", "/skill:review", "/skill:review src", "after"]);`
- [ ] Red: `cargo test --profile fast -p dx-session session_busy_steer_delivers_ordered_once_and_queues_cutover` · `cargo test --profile fast -p dx-session session_queued_skill_restores_binding_and_rejects_changed_document` · `cargo test --profile fast -p dx-session session_skill_occurrences_unique_across_idle_steer_queue_restore` · `cargo test --profile fast -p dx-tui tui_busy_skill_dispatch_uses_skill_delivery` · `cargo test --profile fast -p dx-tui tui_queued_skill_preserves_invocation` · `cargo test --profile fast -p dx-tui pending_skill_admissions_serialize_delivery`. Verify the missing behavior above.
- [ ] Remove TUI busy rejection and the busy actor's warning-only branch together. Prepare under the target's trusted skill catalog, with bounded output and normal admission. Decide Enter as idle vs steering in the actor at admission, not from stale TUI state. Maintain FIFO order during asynchronous loading.
- [ ] Use the existing steering queue and `deliver_steering`; do not commit a prompt on enqueue. Preserve metadata through pending extraction and rollback. On delivery publish one expandable invocation instead of both SkillLoaded and a duplicate user line. Never reinterpret arbitrary plain-text steering as commands.
- [ ] Use ordinary follow-up queue semantics for Ctrl+Q. Bind a queued invocation to its authorized document/version at admission; verify the same target and source on delivery. If changed or no longer permitted, pause and report, do not silently run new content. Persist only metadata permitted by current journaling policy. Preserve dequeue and draft recovery.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 19: Route skills to the viewed member

**Files:** Modify `crates/dx-tui/src/{state/mention,state/discovery,state/member,state/turn,run/keys,bridge,session}.rs`, `crates/dx-session/src/{runtime/actor,runtime/handle,runtime/requests,spawner,children,skills/mod,child_journal}.rs`, `crates/dx-core/src/subagent.rs`.

**Interface / dependency:** T07 ViewKey, T17–18 typed invocation and delivery. Extend T18 to `pub async fn activate_skill(&self, epoch: u64, agent: Option<String>, invocation: SkillInvocation, delivery: SkillDelivery) -> Result<(), SessionError>`; unpack the TUI ViewKey before crossing the bridge. Carry target ID and session epoch with discovery, admission, delivery and rejection. Reuse member wake/steer outcomes rather than creating a second scheduler.

**Reference:** [See commands](../specs/2026-12-24-transcript-and-tui.html#commands)

- [ ] Test `session_skill_target_routes_only_to_resolved_member`, `tui_skill_target_follows_selected_member` and `resumed_member_skill_occurrence_advances_after_restore`: With root and member catalogs containing different review documents, open A, select review, switch to B before reply. Only A receives A's resolved skill. Cover idle wake, busy steer, untrusted or removed target, unknown member skill, session reset and unsupported Ctrl+Q. No root fallback. Gate A at step completion and repeat immediately before and after the idle transition; assert one delivery to A in each run, never both a wake and a steer.
  - Assertion example: `assert_eq!(recipients, ["A"]);`
- [ ] Red: `cargo test --profile fast -p dx-session session_skill_target_routes_only_to_resolved_member` · `cargo test --profile fast -p dx-session resumed_member_skill_occurrence_advances_after_restore` · `cargo test --profile fast -p dx-tui tui_skill_target_follows_selected_member`. Verify the missing behavior above.
- [ ] Resolve skill availability and loading with the member's actual working directory, trust, mode and configured roots. Reuse existing discovery and formatted skill limits. Reject stale epoch/removed targets before delivery. No access to parent-only private instructions.
- [ ] Carry the typed invocation through wake/member command and live steer channels; preserve board delivery markers, queue slot behavior and child replay. Route follow-ups only where normal member queueing is supported; otherwise preserve draft with local explanation. Check switching views during a pending load cannot reroute it.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 20: Unify attached activity drawers

**Files:** Modify `crates/dx-tui/src/{activity,board,ui,state,state/processes,run/commands,run/keys,run/modals}.rs`; test `crates/dx-tui/tests/render.rs`.

**Interface / dependency:** T04 rails, T15 slash grammar. Replace `Activity::open(state: &mut AppState, processes: bool)` with `Activity::open(state: &mut AppState, view: DownView)` extending DownView for Tasks and Mcp. Keep board-specific post reader and agent steering.

**Reference:** [See drawers](../specs/2026-12-24-transcript-and-tui.html#drawers)

- [ ] Test `drawer_tables_share_columns_and_show_hints`, `drawer_status_columns_stay_stable_under_updates`, `drawer_slash_commands_open_drawers_without_reports` and `drawer_rails_follow_mode_tint_in_every_state`: Open each drawer via slash. No transcript report. Compare status start columns for short, long and wide Unicode names at 80 and 36 cells including swarm roster. Selection, scrolling and timers do not shift columns. Narrow widths drop secondary detail before state.
- [ ] Test `process_drawer_stop_requires_confirmation`, `process_stop_state_clears_on_session_switch_and_resume`, `stop_pending_state_is_per_drawer` and `drawer_stop_confirms_through_reply`: From list and output details press s, Esc, then s and Enter. Only confirmed running ID receives one ProcessStop. Exit or reorder before Enter never kills another process. Keep output after completion.
- [ ] Test `render_tasks_and_mcp_drawer_rows` and `drawer_tasks_and_mcp_details_and_actions`: Task details include status, title, description and dependencies without edit actions. MCP pending, ready, empty and failed snapshots render safe details. Enter opens details, Esc backs out, next Esc closes.
  - Assertion example: `assert_eq!(stop_requests, [confirmed_id]);`
- [ ] Red: `cargo test --profile fast -p dx-tui drawer_tables_share_columns_and_show_hints` · `cargo test --profile fast -p dx-tui drawer_status_columns_stay_stable_under_updates` · `cargo test --profile fast -p dx-tui drawer_slash_commands_open_drawers_without_reports` · `cargo test --profile fast -p dx-tui drawer_rails_follow_mode_tint_in_every_state` · `cargo test --profile fast -p dx-tui process_drawer_stop_requires_confirmation` · `cargo test --profile fast -p dx-tui render_tasks_and_mcp_drawer_rows` · `cargo test --profile fast -p dx-tui drawer_tasks_and_mcp_details_and_actions`. Verify the missing behavior above.
- [ ] Replace boolean branching, `report_tasks` and `report_mcp` with typed drawer rows based on existing snapshots. Keep prior agent controls. Maintain selected ID per drawer; invalidate stale detail requests on switch. Reserve space for action hints and allow scroll in long details.
- [ ] Generalize `drawer_row` for optional elapsed and metadata columns. Compute widths once per viewport, measure display cells via existing padding utilities, fixed marker gutter and state start. Right-align times. Keep headers lightweight; no extra table chrome. Reuse it for board roster, not board post text.
- [ ] Move stop handling ahead of process detail-only key routing in `Activity::key`. Revalidate original live ID and epoch on confirmation; reuse output and ProcessStop bridge with pending state. No mouse management buttons. Preserve keyboard controls during refresh.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 21: Drain and resume individual MCP connections

**Files:** Modify `crates/dx-mcp/src/{hub,tool,lib}.rs`; create `crates/dx-mcp/src/admission.rs`. Test with existing fake transports and an explicit held invocation.

**Interface / dependency:** Create generation-local `Admission` shared by all clones of one server's `McpTool`. `try_enter(&self) -> Option<Permit>`; `close(&self)`; `async fn drained(&self)`. Permit owns a shared counter reference and releases on Drop. Add a detached draining owner for the old Running connection.

**Reference:** [See drawers](../specs/2026-12-24-transcript-and-tui.html#drawers)

- [ ] Test `mcp_drain_gate_rejects_clones_and_retires_after_release`, `admission_gate_bounds_active_calls_and_closes_irreversibly` and `drain_retirement_error_is_observed_once_and_pruned`: Hold a call open, begin stop, then try entering from a stale cloned tool. New call rejected before transport, active call finishes normally, unrelated server succeeds, retirement happens only after release. Repeat with dropped future, transport failure, timeout and no active calls.
- [ ] Test `mcp_single_resume_restarts_only_selected_server`, `mcp_duplicate_config_keeps_first_generation`, `mcp_stop_during_prepare_rejects_candidate` and `mcp_shutdown_cancels_outstanding_drain`: Restart one configured server under the original policy. Verify no reconnect for other servers, no stale handle revival, correct normalized tool names after collisions, and shutdown of an uninstalled late connection.
  - Assertion example: `assert!(old_gate.try_enter().is_none());`
- [ ] Red: `cargo test --profile fast -p dx-mcp mcp_drain_gate_rejects_clones_and_retires_after_release` · `cargo test --profile fast -p dx-mcp admission_gate_bounds_active_calls_and_closes_irreversibly` · `cargo test --profile fast -p dx-mcp drain_retirement_error_is_observed_once_and_pruned` · `cargo test --profile fast -p dx-mcp mcp_single_resume_restarts_only_selected_server` · `cargo test --profile fast -p dx-mcp mcp_duplicate_config_keeps_first_generation` · `cargo test --profile fast -p dx-mcp mcp_stop_during_prepare_rejects_candidate` · `cargo test --profile fast -p dx-mcp mcp_shutdown_cancels_outstanding_drain`. Verify the missing behavior above.
- [ ] Serialize check-open/increment and close under one short lock. Hold the permit across the real transport call; release on every return and cancellation. Use a watch or equivalent race-free predicate wait for active=0. Never hold a synchronous lock across await.
- [ ] Split `McpHub::stop` into immediate withdrawal of selected tools/owners/remote names plus owned asynchronous drain and disconnect. Preserve original deadlines, errors and shutdown cancellation; no generic abort of other servers. Old handles remain closed permanently.
- [ ] Refactor `start_one`/`add_tools` to prepare a single connection and install it against the current hub's naming and trust rules. Use a fresh gate on resume. Ensure failed or stale candidates clean up without publishing. Do not expose a bypass around `spawn_mode`, credential isolation or disabled-tool filtering.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 22: Connect session-scoped MCP controls to the drawer

**Files:** Modify `crates/dx-session/src/{compose,driver/mcp,runtime/actor,runtime/discovery,runtime/subscriptions,runtime/handle,runtime/shutdown,children}.rs`, `crates/dx-tui/src/{activity,bridge,session,ui}.rs`.

**Interface / dependency:** T20 drawer + T21 admission gate. Add `McpAction::{Stop, Resume}` and `pub async fn mcp_action(&self, epoch: u64, server: String, generation: u64, action: McpAction) -> Result<(), SessionError>` on `SessionHandle`. Publish typed lifecycle and action availability with `McpServerRow`, not parsed detail strings.

**Reference:** [See drawers](../specs/2026-12-24-transcript-and-tui.html#drawers)

- [ ] Test `mcp_stop_drains_generation_while_turn_runs`, `mcp_stop_generation_member_and_mode_change`, `mcp_resume_failure_stays_retryable`, `mcp_session_switch_during_resume_retires_candidate`, `mcp_shutdown_during_resume_retires_candidate`, `mcp_stop_rejects_captured_child_and_codemode_handles`, `wait_ready_retains_op_result_when_future_is_dropped`, `mcp_watch_rejects_snapshot_from_stale_epoch` and `mcp_stop_under_publication_pressure_omits_disabled_tool_warning`: Stop A during a turn. Observer sees stopping and no new A admissions, B stays available. Invoke A through cloned member and codemode handles while draining and after resume; both old handles must still fail before transport. Mode change cannot restart A. After draining resume A only; disabled tools stay disabled. Switch session during resume; stale candidate is retired, override is not inherited.
- [ ] Test `drawer_mcp_controls_route_actions`, `mcp_controls_validate_epoch_generation_and_running_state`, `compose_stop_suppresses_configured_disabled_tool_warning` and `compose_multi_server_stop_resume_keeps_disabled_warnings_quiet`: s then Esc does nothing. s then Enter targets selected running server once. Stopping ignores repeats. r resumes a user-stopped server, not a configured-disabled/untrusted one. Real failure appears sanitized; hints match both list and details.
  - Assertion example: `assert_eq!(resumed_server_names, ["A"]);`
- [ ] Red: `cargo test --profile fast -p dx-session mcp_stop_drains_generation_while_turn_runs` · `cargo test --profile fast -p dx-session mcp_stop_generation_member_and_mode_change` · `cargo test --profile fast -p dx-session mcp_resume_failure_stays_retryable` · `cargo test --profile fast -p dx-session mcp_session_switch_during_resume_retires_candidate` · `cargo test --profile fast -p dx-session mcp_shutdown_during_resume_retires_candidate` · `cargo test --profile fast -p dx-session mcp_controls_validate_epoch_generation_and_running_state` · `cargo test --profile fast -p dx-session mcp_stop_rejects_captured_child_and_codemode_handles` · `cargo test --profile fast -p dx-session wait_ready_retains_op_result_when_future_is_dropped` · `cargo test --profile fast -p dx-tui drawer_mcp_controls_route_actions` · `cargo test --profile fast -p dx-tui mcp_watch_rejects_snapshot_from_stale_epoch`. Verify the missing behavior above.
- [ ] Add TUI → adapter → runtime handle → ActorCommand routing in idle and busy paths. Capture session epoch, server identity and generation before asynchronous work. Confirm Stop with Enter or Esc. Keyboard-only `r` resumes directly; no mutation when controls are unavailable.
- [ ] Keep user-stop overrides on RuntimeDiscovery for this session, including mode restarts. Withdraw gated tools before yielding; drive drain/start through actor completion messages, not an await blocking unrelated commands. If an active turn owns the registry, close admission immediately and install the new registry at the next safe boundary. Do not enable new actions until safe publication.
- [ ] Factor registry/prompt/root-child publication out of `Session::replace_mcp` to reuse it without replacing the whole hub. Retain mode trust, disabled filtering, codemode, child view and prompt consistency. Rebuild snapshots, not unrelated connections. Apply generation checks to successful and failed replies; retire stale connections. Clear overrides on session change, not ordinary mode change.
- [ ] Cover resume failure and shutdown in-flight. Keep a stopped-by-user state retryable after a failed resume, and explicit errors separate from disabled/skipped configuration. Ensure no child process or task leaks.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 23: Exercise the integrated terminal and guard rendering cost

**Files:** Test `crates/dx-tui/tests/render.rs`, `crates/dx-tui/src/{transcript,run/mouse,run/keys}.rs`, `crates/dx/tests/pty.rs`. Reconcile `README.md` and changed user-facing help.

**Interface / dependency:** All earlier tasks. No new public runtime API. Use existing Ratatui test backend, PTY fixture and cache counters.

**Reference:** [See tools](../specs/2026-12-24-transcript-and-tui.html#tools)

- [ ] Test `integrated_workflow_redraws_without_stale_cells`: Render a mixed streaming turn, navigate to a failed member, inspect nested source, resume root, open palette and all drawers, then resize and cancel. Assert viewport, focus, draft, safe output, no duplicate rows and no stale edge cells across redraws.
- [ ] Test `idle_layout_reuses_entries_and_skips_cold_rebuilds`: Large synthetic history with one running command: advancing only elapsed time must not redo cold layouts/highlighting. Use at most one counter assertion for this contract; retain existing tests on invalidation.
- [ ] Test `pty_f2_focus_reaches_tool_focus_and_restores_draft`, `pty_ctrl_o_retries_login_browser_and_expands_transcript` and `pty_removed_slash_forms_are_rejected_inline`: Use the existing PTY harness only to verify actual terminal input/adapter wiring not covered by unit tests, e.g. F2 escape sequence reaches tool focus and Esc returns to editing.
  - Assertion example: `assert_eq!(draft_after_escape, original_draft);`
- [ ] Red: `cargo test --profile fast -p dx-tui integrated_workflow_redraws_without_stale_cells` · `cargo test --profile fast -p dx-tui idle_layout_reuses_entries_and_skips_cold_rebuilds` · `cargo test --profile fast -p dx pty_f2_focus_reaches_tool_focus_and_restores_draft` · `cargo test --profile fast -p dx pty_ctrl_o_retries_login_browser_and_expands_transcript` · `cargo test --profile fast -p dx pty_removed_slash_forms_are_rejected_inline`. Verify the missing behavior above.
- [ ] Run the workflow at representative 120×40, 80×24 and 36×12 dimensions. Exercise clipboard drag, long combining text, wide emoji, a hidden reasoning boundary, a failed member and partial costs. Compare all eight HTML sections manually. Record any intentionally unsupported environment, not a false pass.
- [ ] Repair only demonstrated integration gaps in their owning modules. Audit docs and completions for removed slash forms, old key hints and obsolete configuration. Keep real CLI commands and model tools distinct from removed TUI aliases.
- [ ] Check performance with incremental updates and cached terminal layout rather than timing-based assertions. No rendering full script bodies just to compute collapsed summaries. Run final verification below once.
- [ ] Green: rerun the red command(s); require all cases above to pass. Checkpoint the diff.

### Task 25: Preserve ChatGPT cache continuity and expose cache read/write statistics

**Files:** Modify `crates/dx-chatgpt/src/{request,response,lib}.rs`, `crates/dx-core/src/{continuation,message,event,usage,metrics/context}.rs`, `crates/dx-session/src/{usage,usage_report,session}.rs` as needed, `crates/dx-tui/src/{state,ui,ui/usage}.rs`, `crates/dx/src/{main,cli}.rs` and docs/tests. Reuse existing `Continuation` state and safe journal paths; never expose raw reasoning or encrypted payload in UI/logs.

**Reference:** User follow-up to ChatGPT-subscription-usage-vs-Pi investigation (`.superpowers/sdd/transcript-and-tui/chatgpt-subscription-usage-vs-pi.md`).

- [ ] Test `chatgpt_cache_request_headers_and_wire_body`, `chatgpt_cache_headers_apply_every_attempt_and_omit_invalid_values` and `chatgpt_request_places_prompt_and_cache_fields`: Assert the ChatGPT request has no top-level `instructions`; the stable system prompt is the leading `developer` input item; `session-id` + `x-client-request-id` headers carry the stable session id; `prompt_cache_key` is clamped to 64 chars without a `dx:` prefix; `include:["reasoning.encrypted_content"]` is sent for reasoning requests; existing tools/body compatibility is preserved.
- [ ] Test `chatgpt_reasoning_continuity_capture_replay_and_resume`, `chatgpt_continuation_rejects_cross_provider_and_malformed`, `chatgpt_continuation_done_items_keep_output_order` and `chatgpt_continuation_terminal_preserves_done_summary`: A response carrying encrypted reasoning plus assistant/function-call item ids emits hidden continuation state; the next request replays reasoning items, completed message/function_call metadata in order, binds them to the same provider/model, and never sends them to other providers/models; raw reasoning text is never displayed, logged, or persisted; resume retains valid continuation state and drops stale model state.
- [ ] Test `legacy_ledger_copy_with_empty_request_id_merges_once`, `ledger_cache_totals_reach_usage_snapshot`, `ledger_entries_persist_cache_and_merge_old_lines`, `usage_ledger_rebuild_preserves_cache_tokens`, `cache_stats_footer_shows_raw_input_and_separate_read_write`, `cache_stats_footer_marks_partial_and_omits_unknown_or_zero_fields`, `cache_stats_footer_drops_details_before_context_and_required_hint`, `cache_stats_panel_shows_read_and_write_rows_consistently` and `human_usage_report_shows_cache_read_and_write_separately`: Journal/usage ledger preserves cache read and write tokens; totals show raw input including cached plus separate cache Read/Write figures (footer/usage panel/CLI consistent formatting, partial/unknown markers preserved, no reclassification of provider input).

- Move the stable system prompt into a leading `developer` input item, matching Pi; keep it byte-stable and keep volatile context out of the leading prefix. Update context measurement tests to count the developer prompt as instructions.
- Mirror Pi cache/session fields: send `session-id` and `x-client-request-id` headers from the existing session id, clamp `prompt_cache_key` to 64 chars using the session id, request `reasoning.encrypted_content`, and replay provider continuation items with stable ids/status. Preserve exact existing tool-call normalization and safe fallback for histories without continuation state.
- Do not implement the excluded P1/P2 follow-ups (tool/output/image inflation, compaction reserve/chunking, explicit default effort, websocket transport, zstd, idle warming, parallel calls, low verbosity).
- Persist cache read/write fields in the usage ledger with backward-compatible defaults; expose separate R/W stats in human usage displays while keeping exact accounting and existing partial-cost/unknown semantics. Update affected mocks/fixtures and validate loopback only.
- Green: run filtered cache/continuity tests (`cargo test --profile fast -p dx-chatgpt chatgpt_` · `cargo test --profile fast -p dx-session ledger` · `cargo test --profile fast -p dx-tui cache_stats` · `cargo test --profile fast -p dx human_usage_report`), affected crate suites, clippy/fmt/diff check. Checkpoint the diff.

## Final verification and acceptance

- [ ] From the repository root in the flake environment, confirm `bwrap`, the musl target and compiler are available. Follow README Development and Install, not a local system toolchain override. Run in one shell, stop on a failed prerequisite and report it:

```bash
set -e
unset DX_MODEL DX_MODE DX_LIVE_TESTS
arch="$(uname -m)"
musl="$arch-unknown-linux-musl"
cc_key=$(printf '%s' "$musl" | tr '-' '_')
cargo_key=$(printf '%s' "$musl" | tr '[:lower:]-' '[:upper:]_')
export "CC_$cc_key=musl-gcc" "CARGO_TARGET_${cargo_key}_LINKER=rust-lld"
cargo build --profile fast -p dx
cargo build --release --locked -p dx-codemode-worker --target "$musl" \
  --bin dx-codemode-worker --example sandbox_probe
artifacts="${CARGO_TARGET_DIR:-$PWD/target}/$musl/release"
install -m 755 "$artifacts/dx-codemode-worker" "${CARGO_TARGET_DIR:-$PWD/target}/fast/"
export DX_TEST_CODEMODE_WORKER="$artifacts/dx-codemode-worker"
export DX_TEST_CODEMODE_PROBE="$artifacts/examples/sandbox_probe"
test -x "$DX_TEST_CODEMODE_WORKER" && test -x "$DX_TEST_CODEMODE_PROBE"
command -v bwrap
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
env -u DX_MODEL -u DX_MODE -u DX_LIVE_TESTS \
  -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
  DX_SANDBOX_TESTS=required cargo test --profile fast --workspace
cargo build --release --workspace
cargo bench --no-run
```

- [ ] If multiple agents are active, apply AGENTS.md worktree, target-dir, locking and nice rules to the commands above. If Nix files, Cargo.lock or deny.toml changed, run `nix fmt` and `nix flake check`; never use `path:.`. Record failures and skipped checks by name. Stop background builds before handoff.
- [ ] Compare the final diff with the spec, not just snapshots. Report evidence for the three screenshots separately: what was reproduced, where the first divergence occurred, which test protects it and anything still unknown. Distinguish provider behavior from dx defects. No assertion of a live-provider fix from a mocked transcript alone.
- [ ] Reopen the offline mockups for review. Check tasks 01–23 and all five review-focus cases. Summarize changed files, behavior, checks and residual risks. Leave changes uncommitted unless specifically authorized.
