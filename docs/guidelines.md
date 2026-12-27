# Guidelines

[Usage](../README.md) · [Architecture](architecture.md) · [Behavior](design.md) · [Configuration](configuration.md) · [Nix](nix.md) · [Developing](../AGENTS.md)

## Mindset

- Correctness, security, and data integrity come first. Then use the smallest complete change that solves the whole problem, including affected callers, tests, docs, and fixtures.
- Reuse existing helpers, patterns, and dependencies before adding new ones. Do not add abstraction, options, configuration, or "for later" code nobody asked for.
- Delete dead or superseded code instead of keeping compatibility layers. Backward compatibility is not required before 1.0.
- Prefer clear, idiomatic Rust that matches the surrounding module. Propagate meaningful errors. VERY IMPORTANT: separate logical blocks with blank lines; if you modify a piece of code, which does not do this - make it easier to scan by adding blank lines.
- Never weaken validation, security checks, resource limits, or error handling to simplify a change.

## Naming and structure

- Follow Rust conventions: `snake_case` modules/functions/variables, `UpperCamelCase` types/traits, `SCREAMING_SNAKE_CASE` constants. Name things for what they mean in dx, not for implementation details.
- Keep modules focused on one responsibility and mirror existing crate boundaries; expose the public surface from `lib.rs` deliberately instead of re-exporting everything.
- Match surrounding names and patterns when editing an existing area. Descriptive test names (for example `compaction_commits_a_projection_only_after_success`) read as behavior statements.
- Put shared behavior in the owning shared module, not copied into each caller or provider. Do not create a new helper for one call site unless it clarifies intent.

## Rust and dependencies

- Workspace: Rust 2024 edition, MSRV 1.90. Prefer the flake toolchain when Nix is available (`nix develop -c ...` or `nix shell nixpkgs#<package> -c ...`); otherwise use rustup or the system toolchain with a matching `rust-version`, plus installed tools such as cargo-nextest, cargo-deny, rustfmt, clippy, and Bubblewrap as needed. If required tools or a toolchain are missing, ask the user to install them unless the user has explicitly allowed autonomous installation.
- Shared dependencies belong in `[workspace.dependencies]`; crates opt in with `.workspace = true`. Use the latest compatible version.
- `unsafe_code = "forbid"` is workspace policy. Ask before relaxing it; never add a local `allow`.
- Prefer structured errors (`thiserror` enums, typed results) and propagate them. Do not silently drop failures or log sensitive values.
- Keep layers clean: core contracts in `dx-core`, application orchestration in `dx-session`, presentation in frontends, binaries in `dx`. See [Architecture](architecture.md).
- Comments explain *why* when the code cannot show it; avoid narrating the code.

## Configuration, secrets, and logs

- Config property names and schema live in [configuration.md](configuration.md). When adding a TOML setting, update `config.rs`, the Nix module settings if applicable, the docs, and trust/restriction logic together.
- Secrets never belong in TOML, Nix stores, logs, journals, error messages, or generated files. Credentials come from environment variables or owner-only `auth.json`; MCP config stores variable *names* only.
- Never track `.env` or use it as a build input. `.dockerignore` stays an allow-list and excludes `.env` and `.dx/`.
- Never print raw provider responses, tool arguments, login links, skill bodies, tokens, or user prompts in diagnostics unless already designed as safe output.
- Plan mode is a safeguard, not a complete security boundary: reads are not limited to the project, and the sandbox does not prevent data reaching a provider.

## Tests

- Test observable behavior, not constants, cosmetic output, or internal bookkeeping. Use at most one counter assertion per documented performance contract.
- Prefer table-driven tests. Test keys and rendering in `dx-tui`; reserve PTY tests for cross-component wiring.
- Add a deterministic regression test for every bug fix. Never use `#[ignore]`; fix or delete flaky tests. Never cut security or data-integrity coverage to reduce test counts.
- Default tests must be hermetic: loopback mocks, temporary XDG directories, temporary projects, no external services, no real credentials, no user state.
- Live provider tests cost money. Leave `DX_LIVE_TESTS` unset and never automate or run live requests without explicit permission.
- While iterating, run filtered tests: `cargo test --profile fast -p <crate> <filter>`. Run the full suite only for final verification.
- Keep test fixtures under a crate's `tests/fixtures` or `tests/support`; Nix packages those directories wholesale.

## Git and commits

- Never commit, stash, reset, merge, or revert without permission; temporary test repos and isolated worker worktrees are fine.
- If making commits: the title must be a Conventional Commit (`type(scope): lowercase imperative subject`, optional `!` for breaking changes; common types `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `build`, `ci`, `chore`), and the description/body must be empty unless the user asks for one.
- Subjects describe observable behavior, not file names. Sign every commit if possible (`git commit -S`). Do not rewrite or squash shared history without permission.
- Keep each commit coherent and reviewable. Do not mix unrelated cleanup into a feature or fix.

## Worktrees and parallel agents

- When multiple writers work at the same time, ask whether each writer gets a separate `git worktree` outside the main checkout. Never edit another agent's worktree.
- Integrate by rebase or squash onto `master`; squashes keep the commit title only.
- Share `CARGO_TARGET_DIR=<worktrees-root>/target` while iterating. For final verification, use a private `CARGO_TARGET_DIR=<worktrees-root>/target-<slug>` and delete it immediately afterward.
- Use `nice -n 10` for other Cargo commands. When multiple agents are active, prefix full workspace Clippy and test commands with `flock /tmp/dx-verify.lock nice -n 5`.
- Never build under `/tmp`. Stop background builds before handoff.

## Verification

Use the repository [verification skill](../.agents/skills/verification/SKILL.md) before claiming work is complete. At minimum:

- Run relevant filtered tests while iterating; run full formatting, Clippy, tests, and release build before handoff as described in the skill.
- Report every failed or skipped check. Do not claim a check passed without running it.
- The optional pre-commit hook (`.githooks/pre-commit`) checks whitespace and, for Rust/Cargo changes, formatting and Clippy. Enable it with `git config --local core.hooksPath .githooks` unless another hook path is configured.
- CI uses `--locked`, `--all-targets --all-features`, and release builds, so it is authoritative over the local hook.
- Verify all the relevant documentation was updated.

## Nix, Docker, and CI

- When `flake.nix`, `flake.lock`, `nix/**`, `Cargo.lock`, or `deny.toml` change, run `nix fmt` and `nix flake check`.
- Use `nix build --no-link` to preserve `result`. Use `git add -N <file>` for new flake inputs. Never use `path:.` because it copies `.env` into the public Nix store.
- Keep GitHub Actions and Docker images pinned. Update tags and hashes together. Bump `Cargo.toml` `rust-version`, `RUST_TOOLCHAIN` in `.github/workflows/release.yml`, and the Dockerfile builder image together.
- Keep Nix source inputs as an explicit allow-list; add new embedded/test files under `tests/fixtures` or `tests/support` so packaging includes them.

## Documentation

- Keep docs concise, normative, and specific. Match `docs/design.md`'s direct style; avoid marketing prose and filler.
- Update the relevant doc when user-visible behavior, configuration, Nix options, or development workflow changes.
- Keep examples copy-pasteable and runnable without live credentials or user state; link to focused guides instead of growing the README. Verify relative links/anchors and static example checks whenever docs change.
- `docs/design.md` is the behavior contract; `docs/architecture.md` maps the code; `docs/configuration.md` is the TOML reference; `docs/nix.md` covers packaging and modules; `docs/troubleshooting.md` records actual diagnostics; this file covers how to work on dx.
