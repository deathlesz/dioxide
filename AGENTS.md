# Developing dx

## Working rules

- Backward compatibility is EXPLICITLY NOT required before 1.0.
- Never commit, stash, reset, merge, or revert without permission. Temporary test repos and isolated worker worktrees are fine.
- Write idiomatic Rust. Separate logical blocks with blank lines and propagate meaningful errors. Ask before relaxing `unsafe_code`; never add a local `allow`.
- Use the latest compatible dependencies. Declare them in `[workspace.dependencies]` and opt in per crate with `.workspace = true`.
- Keep secrets out of logs, journals, and generated files. Never track `.env` or use it as a build input.

## Builds

- Use the flake's toolchain. For missing tools, use `nix shell nixpkgs#<package> -c <command>` or `nix develop -c <command>`.
- While iterating, run only filtered tests: `cargo test --profile fast -p <crate> <filter>`.
- Never build under `/tmp`. Stop your background builds before handoff.

## Parallel agents

Only when multiple agents are working at the same time:

- Ask user if each writer gets a separate `git worktree` outside the main checkout. Never edit another agent's worktree. Integrate by rebase. Squashes into `master` keep only the commit title.
- Prefix full workspace Clippy and test commands with `flock /tmp/dx-verify.lock nice -n 5` before `cargo`. For other Cargo commands, use `nice -n 10`.
- Share `CARGO_TARGET_DIR=<worktrees-root>/target` while iterating.
- For final verification, use a private `CARGO_TARGET_DIR=<worktrees-root>/target-<slug>` to avoid stale artifacts. Delete it immediately afterward.

## Tests

- Test observable behavior, not constants, cosmetic output, or internal bookkeeping. Use at most one counter assertion per documented performance contract.
- Prefer table-driven tests. Test keys and rendering in `dx-tui`; reserve PTY tests for cross-component wiring.
- Add deterministic regression tests for fixes. Fix flaky tests or delete them; never use `#[ignore]`. Never cut security or data-integrity coverage to reduce test counts.
- Use loopback mocks and temporary XDG directories. Default tests must not need external services, real credentials, or user state.
- Live provider tests cost money. Never automate live OpenRouter requests or run them without explicit permission.

## Final verification

Run once from the repo root. Build the static worker and musl `sandbox_probe` as described in [README.md](README.md#development). Export `DX_TEST_CODEMODE_WORKER` and `DX_TEST_CODEMODE_PROBE` with their paths. Required sandbox tests need both binaries and working `bwrap`.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
env -u DX_MODEL -u DX_MODE -u DX_LIVE_TESTS \
  -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
  DX_SANDBOX_TESTS=required cargo test --profile fast --workspace
cargo build --release --workspace
cargo bench --no-run
```

Report any failed or skipped checks.

## Nix and CI

- When Nix files, `Cargo.lock`, or `deny.toml` change, run `nix fmt` and `nix flake check`.
- Use `nix build --no-link` to preserve `result`. Use `git add -N <file>` for new flake inputs. Never use `path:.` because it copies `.env` into the public Nix store.
- Keep CI actions and Docker images pinned. Update tags and hashes together. Bump `rust-version`, `RUST_TOOLCHAIN`, and the Dockerfile builder image together.
- Keep `.dockerignore` as an allow-list. Exclude `.env` and `.dx/`.
