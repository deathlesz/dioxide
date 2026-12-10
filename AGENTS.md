# AGENTS.md

## Overview

dx is a Linux-first Rust coding agent (version 0.1.0) with a full-screen TUI, a headless CLI, and three routes (OpenRouter, OpenCode Go, and ChatGPT subscriptions) behind one merged catalog.

- [docs/design.md](docs/design.md) is the authoritative behavior specification.
- [README.md](README.md) is the user-facing introduction.
- [docs/nix-modules.md](docs/nix-modules.md) documents the NixOS and Home Manager modules.

The 0.1.0 feature set is complete (coding and plan modes, skills, MCP clients, Nix modules, session recall, per-tool toggles, task graph, subagents, and worktrees). Ongoing hardening and performance work must preserve the contracts in `docs/design.md`. Start new implementation work only when the user explicitly asks for it.

## Working rules

- **Preserve user work.** Never commit, stash, reset, merge, or revert anything without permission. Temporary Git repos created by tests and worktrees created for isolated child workers are fine.
- **Keep crate boundaries clean.** Core, provider, tools, sandbox, and UI stay separable. Provider and tool crates must never depend on `dx-tui`.
- **Dependencies.** Use the latest non-conflicting version, declare it in `[workspace.dependencies]`, and opt in per crate with `.workspace = true`.
- **Code style.** Write straightforward, idiomatic Rust. WRITE WITH BLANK LINES BETWEEN LOGICAL CODE BLOCKS LIKE A HUMAN CODER DOES! Propagate meaningful errors. `unsafe_code` is forbidden workspace-wide — raise it before relaxing the lint instead of adding a local `allow`.
- **Nix builds.** `result` is an ignored symlink into the Nix store; pass `--no-link` instead of rewiring it.

## Parallel agents and build resources

Several agents may build at once on a machine with limited CPU, RAM, and disk, so builds are throttled and serialized.

- **Shared target dir for focused runs.** Use `CARGO_TARGET_DIR=<worktrees-root>/target` shared by every worktree for focused `-p` builds and tests. Never create private target dirs under `/tmp`.
- **Private target dir for the final full suite.** Worktrees of the same workspace can reuse each other's stale artifacts in a shared target dir (wrong test binaries, foreign `rmeta`, clobbered executables), so the one full verification pass uses `<worktrees-root>/target-<slug>` and deletes it right afterwards; each costs gigabytes of disk.
- **Throttle every cargo command.** Prefix it with `nice -n 10`.
- **Focused tests while iterating.** Run only `-p <crate>` tests with a filter. Run the full workspace verification (fmt, clippy, full test) once, at the end of the work.
- **One full suite at a time.** Wrap the full clippy and test commands as `flock /tmp/dx-verify.lock nice -n 5 <command>`.
- **Clean up after yourself.** Kill any background cargo you started before you stop or hand off. Pausing an agent does not stop shell commands it already launched.
- **Own worktree per writer.** One writer per worktree, created with `git worktree add` outside the main checkout. Never edit another agent's worktree. Integrate by rebase; a squash into `master` keeps only the commit title, with no description.

## Workspace layout

Rust edition 2024, resolver 3.

| Crate | Contents |
| --- | --- |
| `dx-core` | Conversation model, `Provider`/`Tool` traits, `Policy`, `AgentEvent`, agent loop, context budgeting, journal and usage records, question/sandbox interfaces, task graph (`task`), child-agent identity/limits/registry/notices (`subagent`), and worktree interface (`worktree`). |
| `dx-http` | HTTP/TLS client builders, `HttpStream`, capped body reads, the SSE decoder, and the `test_support` loopback server. |
| `dx-openai` | OpenAI-compatible transport shared across providers, with Chat Completions support for OpenRouter and Go: stream assembly over `dx-http`, shared route plumbing, prompt serialization, usage and error mapping. |
| `dx-chatgpt` | First-party OpenAI Responses API for ChatGPT subscribers and account-specific model discovery. |
| `dx-openrouter` | OpenRouter catalog, attribution headers, and `reasoning` request shape. |
| `dx-opencode` | OpenCode Go catalog, endpoints, `x-opencode-session` header, and `reasoning_effort` request shape. |
| `dx-tools` | `read_file` (text and images), `write_file`, `edit_file`, `apply_patch`, `codemode`, `ask_user_question`, `present_plan`, `recall`, `bash`, managed-process tools, `spawn_agents`, `agent_wait`, `agent_status`, and `task_*` tools, plus the injected `AttachmentStore` image storage is written through. |
| `dx-mcp` | MCP server lifecycle over `rmcp` (stdio and Streamable HTTP), tool discovery, per-server plan-mode trust, credential-free `ServerConfig`, bounded result rendering. The `mcp__server__tool` naming contract lives in `dx-core` and is used here and by the UI. |
| `dx-sandbox` | Bubblewrap planning and isolated codemode-worker profiles: fd-pinned read-only mounts, private scratch, seccomp, descriptor closing. |
| `dx-codemode-protocol` | Private versioned stdio messages and framing shared by dx and the worker. |
| `dx-codemode-worker` | Standalone static QuickJS executable; no tool registry or provider access. |
| `dx-tui` | Dashboard, render cache, slash-command table, markdown, clipboard, terminal lifecycle. |
| `dx` | CLI, config resolution, root/instruction discovery, skill discovery and Git install, session/usage storage, journal search (`recall`), compaction wiring, headless renderer, composition. |

**Runtime paths:**
- State lives under `$XDG_STATE_HOME/dx`: `sessions/<id>/journal.jsonl` (created on first record, not at startup), `usage/`, `logs/dx.log` (created on first record), `trust.json`, and `auth.json`.
- Config merges in order (highest precedence first): CLI flags, environment, `--config`, project `.dx/config.toml`, user `$XDG_CONFIG_HOME/dx/config.toml`, system `/etc/xdg/dx/config.toml`, defaults.
- dx discovers skills under `<project-root>/.dx/skills`, then contained skills in `<project-root>/.agents/skills`, then the user and system roots and configured `skills.paths`. `.agents/skills` is discovery-only for dx; it is not an install/update target and adds no plan sandbox mount.

## Development environment

Tools from `flake.nix` are already on `PATH` in the developer shell: nixpkgs' Rust toolchain (the same `rustc`, `clippy`, and `rustfmt` the flake builds and checks with), `rust-analyzer`, `cargo-nextest`, `cargo-deny`, `cargo-audit`, `nixfmt-tree`, `bwrap`, and `nsjail`. Use them instead of installing separate toolchains.

- Need a tool that isn't on `PATH`? Run `nix shell nixpkgs#<package> -c <command>` (or wrap commands in `nix develop -c ...` if the dev shell isn't loaded; `.envrc` uses the flake).
- Bubblewrap's binary is `bwrap`, not `bubblewrap`; `Bubblewrap::discover()` looks for `bwrap` on `PATH`.
- Published repo: `github.com/deathlesz/dioxide`. Root `.env` is untracked, ignored by dx, and must never be tracked or used as a build input.

## Testing

The test suite is hermetic: a loopback HTTP/SSE server mocks OpenRouter, `portable-pty` drives the real TUI, temp directories replace XDG state/config, and the PTY harness shadows `notify-send` with a recording no-op. Never make tests depend on the network, a real API key, or the user's XDG directories.

Test harnesses strip `DX_MODEL` and `DX_MODE` from child processes; the command below also strips them for in-process config tests:

```bash
env -u DX_MODEL -u DX_MODE -u DX_LIVE_TESTS DX_SANDBOX_TESTS=required \
  cargo test --profile fast --workspace
```

- `DX_SANDBOX_TESTS=required` makes host Bubblewrap tests mandatory (without it they skip when namespaces aren't available, which is expected inside a Nix build sandbox).
- **Live provider tests are opt-in.** `crates/dx/tests/live.rs` exercises the real endpoints and spends real money; CI never sets `DX_LIVE_TESTS`, so the suite runs hermetic. Without it every live test returns after printing why it made no request. `DX_LIVE_TESTS=1` runs the routes whose key is in the environment (`OPENCODE_GO_API_KEY`, `OPENROUTER_API_KEY`); `DX_LIVE_TESTS=required` fails instead of skipping a route with no key. They check a streamed reply with real tokens and spend, a tool round trip, and a headless `dx run` in a temp checkout that writes a file and records its cost; a delegating run is checked when the model chooses to spawn a child. Prompts and output caps are tiny (a full run costs a few cents), the routes' models are overridable with `DX_LIVE_OPENCODE_MODEL` and `DX_LIVE_OPENROUTER_MODEL`, and the environment's proxy settings are inherited because these need the real network. Run them with `DX_LIVE_TESTS=1 cargo test --profile fast -p dx --test live -- --nocapture`. Never add a live request to the default suite.
- Loopback fake servers are only reachable when the proxy environment is cleared. The child harnesses strip `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and their lowercase spellings from every spawned `dx`, but an in-process loopback test (for example the router/session tests in `crates/dx`) inherits the developer shell, so run it under `env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy -u ALL_PROXY -u all_proxy cargo test …`. Production proxy behaviour is unchanged.
- Use `--profile fast` for the full suite — it optimizes dependencies while keeping workspace rebuilds cheap.
- **Test quality:**
  - Every test must be able to fail on an observable behavior or safety property. Skip tests that merely restate constants, defaults, static tables, or cosmetic output.
  - Prefer table-driven tests over per-key/per-color/per-string variants. Keep keystroke and rendering tests in `dx-tui` unit tests; reserve PTY tests for cross-component wiring.
  - Assert on output, not internal bookkeeping (counter assertions are allowed only for a documented performance contract, at most one per contract).
  - Flaky tests are bugs: fix the race or delete the test. Never `#[ignore]` it; the suite must pass with default parallelism.
  - Protect the security and data-integrity tier (sandbox isolation, policy gate, journal/resume, no-replay, provider parsing, atomic edits, worktree isolation) — add tests there first and never delete them to trim test counts.
  - Add deterministic regression tests for bug fixes.

## CI and releases

GitHub Actions in `.github/workflows/`:

- `ci.yml` runs on every PR and push to `master`. The `cargo` job runs fmt, clippy, the full suite with `DX_SANDBOX_TESTS=required` (host Bubblewrap, with Ubuntu's AppArmor user-namespace restriction lifted), and `cargo bench --no-run`. The `nix` job runs `nix flake check`, with the Nix store cached in the Actions cache.
- `release.yml` runs on `vX.Y.Z` tags. It refuses a tag that does not match `workspace.package.version`, reruns CI, builds glibc binaries for `x86_64` and `aarch64` on native Ubuntu 22.04 runners (glibc 2.35 baseline), and publishes them with `SHA256SUMS`, `install.sh`, and generated notes.
- `docker.yml` builds the `Dockerfile` image on native amd64 and arm64 runners, with cargo-chef layers in the Actions cache, and pushes a multi-arch `ghcr.io/deathlesz/dioxide` (`edge` from `master`, semver tags from releases). PRs build without pushing.
- `.dockerignore` is an allow-list of build inputs, so `.env` and `.dx/` can never enter an image. Keep it that way.
- Everything is pinned. CI and release builds use Rust 1.90.0 (`RUST_TOOLCHAIN`, the workspace's `rust-version`). The Dockerfile uses `image:tag@sha256:…` bases (Rust 1.90.0, Debian trixie). Actions are pinned as `owner/action@<commit-sha> # vX.Y.Z`. When bumping any of them, change the tag and the hash together. When raising the toolchain, raise `rust-version`, `RUST_TOOLCHAIN`, and the Dockerfile builder image together.

## Verification

Run from the repo root after changes:

```bash
# every time (export DX_TEST_CODEMODE_WORKER and DX_TEST_CODEMODE_PROBE first;
# see the fixture note below)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
env -u DX_MODEL -u DX_MODE -u DX_LIVE_TESTS DX_SANDBOX_TESTS=required \
  cargo test --profile fast --workspace
cargo build --release --workspace
cargo bench --no-run
# only when Nix, Cargo.lock, or deny.toml changed: builds the package and runs
# every flake check (tests, clippy, rustfmt, cargo-deny, cargo-audit, the module
# check, and nixfmt)
nix fmt
nix flake check
```

- The codemode integration tests run the static `dx-codemode-worker` and its `sandbox_probe` example under Bubblewrap. Build them as README Development describes (or take the worker from `nix build --no-link --print-out-paths .#dx`'s `bin/`; the probe needs the musl build) and export `DX_TEST_CODEMODE_WORKER` and `DX_TEST_CODEMODE_PROBE` before the full suite; under `DX_SANDBOX_TESTS=required` a missing artifact fails the test instead of skipping, and without the two variables those tests skip. CI and the `dx-tests` flake check set both. `--no-link` outputs have no GC root, so copy the two binaries somewhere stable (for example `target/test-artifacts/`) before the next store collection.

- The flake builds with crane: third-party crates compile in their own derivation, keyed only by the manifests and `Cargo.lock`, and the package and `checks.<system>.dx-tests` reuse it. A source edit recompiles only the workspace; a dependency or lockfile change rebuilds everything. `nix build .#dx` does not run the tests; build `.#checks.x86_64-linux.dx-tests` to run just the suite, which uses the `fast` profile and cargo-nextest (every test binary concurrently, no retries). The vendored crates are flattened into one store path on purpose: each input store path is a bind mount in the Nix builder, and the planning sandbox re-binds every host mount per launch.

- Flakes read source through Git, so `nix build` and `nix flake check` ignore untracked files. Mark a new file with `git add -N <file>` (intent to add: nothing is staged or committed) so the flake sees it. Never use `path:.`: it copies the whole directory, untracked `.env` included, into the world-readable Nix store.
- The flake is Linux-only (`x86_64-linux`, `aarch64-linux`). Nix code is formatted with nixfmt (`nix fmt`); the `nix-format` check enforces it. `deny.toml` holds the license, ban, and source policy for the `dx-deny` check; `dx-audit` checks the lockfile against the pinned `advisory-db` input (`nix flake update advisory-db` refreshes it).
- Explicitly report any check you didn't run or couldn't pass. Live OpenRouter requests require explicit user authorization (they cost money) and are never automated.

## Safety and architectural invariants

- **Project trust.** Project config is restricted until trusted. Decisions are saved per canonical project root in `$XDG_STATE_HOME/dx/trust.json` and bound to the SHA-256 of the project config file (editing re-prompts). Never auto-trust, never trust system config, never extend trust by prefix or subdirectory, and never persist `--trust-project`. A trusted project may set the provider endpoint and MCP servers (intentional, and the prompt says so). Extend `FileConfig::requires_trust` as the single predicate — never duplicate it.
- **Plan mode.** Enforce restrictions in one place — the core policy gate and the sandbox — so subagents and local MCP servers inherit them. Fail closed: if the sandbox cannot start, return an error instead of running unsandboxed.
- **Autonomous coding mode.** Coding mode has no approval prompts, dangerous-command classifiers, run grants, or permission-widening callbacks. For example, a dirty working tree refuses an isolated worker with an error rather than asking. Trusted remote MCP tools can still have side effects dx cannot enforce.
- **No replay on doubt.** Never automatically retry a possibly side-effecting tool after a failure, stream error, or resume. The journal records dispatch intents and results so indeterminate outcomes are reported, never replayed.
- **Subagents.** Single-level, non-blocking, never merged. `spawn_agents` returns immediately; finished child reports land on the parent's notice queue (separate from steering, which waits for the current step's tool calls before the next model request). Reports are delivered once, at an idle-wake turn or immediately before the next prompt; `agent_wait` consumes notices for the reports it returns. Isolated workers' worktrees and branches are reported and preserved — never merged, applied, or committed. A child's tools are its role's list intersected with the parent's, minus `spawn_agents`, `agent_wait`, `agent_status`, `ask_user_question`, and `present_plan`; a role with `bash` is still not a read-only boundary.
- **MCP credentials.** Config holds environment variable *names* only, never values. `dx-mcp` reads them at spawn time, `ServerConfig` holds no secrets (`Debug` prints names only), every configured name joins the shell deny list, and local plan-mode servers do not receive them. Reject any new `[mcp.servers.*]` field that could hold a secret value.
- **API keys and secrets.** Keep credentials out of Nix-generated files, logs, and journals. `OPENROUTER_API_KEY` and `OPENCODE_GO_API_KEY` each win over the matching entry in `$XDG_STATE_HOME/dx/auth.json` (owner-only, written atomically by ChatGPT sign-in, API-key login, and local sign-out). That file is the only non-env credential store, must never become a build input, and must never be printed, logged, or journaled. Stripping known credential vars (`OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `OPENAI_API_KEY`) from shell commands is accidental-leak reduction, not a security boundary.
