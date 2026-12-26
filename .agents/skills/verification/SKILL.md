---
name: verification
description: 'Run dx verification: filtered tests, formatting, Clippy, sandbox tests, release builds, Nix checks, and test placement. Use before claiming work is complete or changing test/build setup.'
---

# Verification

Read `docs/guidelines.md` for working rules. Prefer the flake toolchain if Nix is available (`nix develop -c ...` or `nix shell nixpkgs#<package> -c ...`); otherwise use rustup or the system Rust toolchain matching `Cargo.toml` `rust-version`, with nextest, cargo-deny, rustfmt/clippy, and Bubblewrap installed as needed. If required tools or a toolchain are missing, ask the user to install them unless the user explicitly allowed autonomous installation. Never build under `/tmp`.

## While iterating

- Run only filtered tests:
  ```bash
  cargo test --profile fast -p <crate> <filter>
  ```
- Build/test artifacts in a worktree use a per-worktree target dir (e.g. `CARGO_TARGET_DIR=<worktrees-root>/target-<slug>`); share `<worktrees-root>/target` across agents only while iterating. Delete private final target dirs immediately afterward.
- Stop background builds before handoff. Use `nice -n 10` for Cargo commands; when multiple agents are active, prefix full workspace Clippy/tests with `flock /tmp/dx-verify.lock nice -n 5`.
- Unset proxy variables for loopback/PTY tests (`env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy`).
- Never use `#[ignore]` to park a flaky or failing test; fix or delete it.

## Final verification

Run once from the repo root after building the sandbox test binaries. The static worker and `sandbox_probe` are built with the musl environment described in [README.md](../../../README.md#development):

```bash
# After setting up the musl target/toolchain and building dx-codemode-worker + sandbox_probe
export DX_TEST_CODEMODE_WORKER="$PWD/target/$musl/release/dx-codemode-worker"
export DX_TEST_CODEMODE_PROBE="$PWD/target/$musl/release/examples/sandbox_probe"

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
env -u DX_MODEL -u DX_MODE -u DX_LIVE_TESTS \
  -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
  DX_SANDBOX_TESTS=required cargo test --profile fast --workspace
cargo build --release --workspace
```

Run only relevant parts while iterating, but do not claim full verification without running the full checks above from the repository root. Report every failed or skipped check.

Sandbox-required tests need both binaries and a working `bwrap` with user namespaces. If the environment cannot provide them, say so explicitly instead of silently skipping.

Verify all the relevant documentation was updated.

## Different change types

- **Nix / Cargo.lock / deny.toml**: also run `nix fmt` and `nix flake check`. Use `nix build --no-link` when checking builds and avoid `path:.`.
- **Workflow / packaging**: CI release workflow runs `--locked`; `sh tests/install.sh` covers installer behavior without network/Docker; `sh tests/docker.sh` needs Docker and a local edge image.
- **Pre-commit hook** (optional locally): `git diff --cached --check`, then for Rust/Cargo changes `cargo fmt --all -- --check` and `cargo clippy --workspace --lib --bins --tests --locked -- -D warnings`. CI's `--all-targets --all-features` check is authoritative.
- **Live providers**: leave `DX_LIVE_TESTS` unset; never run or automate live requests without explicit permission.

## Where to add tests

- Provider: provider crate `tests/provider.rs` loopback suite; `dx-session/src/providers.rs`; `dx/tests/routing.rs`; `dx/tests/doctor.rs` for credential output.
- TUI command: `dx-tui/src/commands.rs` table/arity tests; `run/commands.rs` handlers; `dx-tui/src/session.rs` adapter; `dx-tui/tests/render.rs`; `dx/tests/pty.rs` only for end-to-end wiring.
- Tool: `dx-tools/tests/tools.rs`; `dx-core` policy/agent tests; `dx-session/src/system_prompt.rs` guidance coverage; `dx-session` runtime and `dx/tests/headless.rs`.
- Frontend: `dx-session/src/runtime/tests.rs` adapter tests plus frontend state/render or subprocess tests.
- Config/Nix: `dx-session/src/config.rs` merge/trust tests; `nix/checks/modules.nix` for module behavior.

Prefer deterministic, table-driven, behavior-focused tests with loopback mocks and temporary XDG/project directories. Never test live credentials or user state.
