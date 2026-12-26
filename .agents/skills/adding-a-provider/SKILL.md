---
name: adding-a-provider
description: 'Add or change a model provider route in dx: endpoint, catalog, streaming, auth, login, routing, settings, and tests. Use when adding a provider or changing provider wire behavior.'
---

# Adding a provider

Read `docs/architecture.md` and `docs/configuration.md` first. Reuse the shared HTTP/stream/retry/auth plumbing before writing new code.

## What already exists

- `dx-core/src/provider.rs` — `Provider`, `ProviderRequest`, `ModelInfo`, `ProviderEvent`, `ProviderError`, reasoning profile.
- `dx-core/src/route.rs` — canonical route ids and aliases. Persisted pins only use canonical ids.
- `dx-http` — TLS roots, proxy policy, capped bodies, SSE framing.
- `dx-openai` — shared OpenAI-compatible stack: `adapter::{ChatClient, ChatRoute, CatalogRoute}`, `wire::WireHooks`, message serialization, SSE assembly, retry/replay guards, error mapping, `test_support::{FakeServer, Reply, sse_frame}`.
- `dx-session`: `providers.rs` (`Route`, `RoutingProvider`, catalog cache, route clients, limits), `auth.rs` (saved credentials), `compose.rs`, `model_select.rs`, runtime actor credential handlers.
- `dx-chatgpt` — reference for a non-Chat-Completions API using the Responses API directly over `dx-http`.

Reuse shared transport behavior instead of copying streaming, tool-call assembly, retry, proxy, TLS, or redaction logic into a provider.

## Wiring checklist

1. **Route identity**
   - Add the canonical id to `dx-core/src/route.rs` (`ALL`, display name, aliases if needed).
   - Add the variant and matches in `dx-session/src/providers.rs`: `Route::{ALL, id, from_id, stores_api_key, label}`, `Clients`, `RoutingProvider::new`, `set_credential`/special credential setters, `replace_entry`, catalog scope, `usage_limits`, `unavailable`, and route-specific endpoint handling.
2. **Provider crate**
   - Add `crates/dx-<name>` with `Cargo.toml` using workspace dependencies; add path dependency to `dx-session/Cargo.toml` and workspace dependencies if needed.
   - OpenAI-compatible: implement over `dx_openai::adapter::ChatClient` with `ChatRoute`/`CatalogRoute` and `WireHooks` only for differences. Direct Responses/other APIs: implement `Provider` using `dx-http` and reuse `dx-openai` retry/error helpers where compatible.
   - Implement `list_models`, `model_info` (preserve exact ids), and `stream`. Call `request.set_route(...)` so measurements carry the route. Never echo secrets or raw provider response bodies in errors.
   - Keep provider-only behavior (headers, models endpoint, auth refresh, usage limits, refusal/error classification) in the crate; keep cross-provider behavior in `dx-openai`/`dx-http`.
3. **Auth, settings, and routing**
   - Add credential env/settings fields in `dx-session/src/config.rs` if key-based; update `auth.rs` (`AuthFile`, normalize, save/remove, `environment_variables`) and `AuthSources`/runtime snapshots.
   - Update `model_select.rs` accepted-route wording, `last_model.rs` authentication checks, and actor `credential_changed`/save/logout matches.
   - `RoutingProvider::stream_with` must never fall back to a different route when credentials/model are missing. Same model id on two routes remains separate by route.
   - Catalog cache scope includes route + endpoint (+ revision for subscriptions); never include secrets.
4. **CLI and TUI surfaces**
   - `crates/dx/src/cli.rs` `LoginProvider`; `main.rs` `apply_auth`, login/logout dispatch, provider warnings; `login.rs` if custom flow; `doctor.rs` credential checks and JSON.
   - `dx-tui`: `commands.rs` `PROVIDERS`, `state/login.rs` `ProviderPicker`/forms/begin-login, `run/commands.rs` login/logout handlers, `bridge.rs` `AuthSnapshotExt`, UI labels/usage.
   - Update exhaustive matches; fixed-size provider arrays and route-list tests catch omissions.
5. **Tests**
   - Provider crate `tests/provider.rs` loopback tests using `FakeServer`: catalog parsing/fallback, auth headers, text/tool/reasoning/usage streaming, retries/replay guard, errors/redaction, missing credentials/endpoint.
   - `dx-session/src/providers.rs` route table/catalog/credential isolation; `dx/tests/routing.rs` CLI routing; `dx/tests/doctor.rs` for credential redaction. Add `dx/tests/live.rs` only when live coverage is requested; never run live requests without permission.
6. **Docs**
   - Update `docs/configuration.md` if settings/env change; `docs/design.md` D05 for behavior; README sign-in text if user-facing. Update `nix/modules/settings.nix` and `docs/nix.md` only for exposed Nix settings.

## Pitfalls

- `ProviderRequest` carries retry, cache, measurement, session id, and reasoning fields; preserve them rather than constructing partial requests.
- Subscription routes (`stores_api_key() == false`) have separate login/refresh storage, not an API-key slot.
- A failed catalog refresh for one route must not remove other routes; a missing credential must not silently switch billing routes.
- Do not leak provider response bodies, tokens, or authorization headers through errors or logs.
