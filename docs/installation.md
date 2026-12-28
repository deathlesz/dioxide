# Installation

[Usage](../README.md) · [Authentication](authentication.md) · [Configuration](configuration.md) · [Troubleshooting](troubleshooting.md)

## Platform limits

- **Linux only.** dx has no Windows or macOS build. Prebuilt releases cover `x86_64` and `aarch64` Linux; other architectures must build from source.
- **Prebuilt requirements:** the prebuilt `dx` binary needs glibc 2.35 or newer (`x86_64`/`aarch64` GNU targets). The companion `dx-codemode-worker` is a static musl executable that must sit beside the real `dx` executable.
- **Bubblewrap:** plan mode and codemode require `bwrap` with unprivileged user namespaces enabled. Ubuntu 24.04 restricts these through AppArmor by default; the release CI enables them with `sudo sysctl --write kernel.apparmor_restrict_unprivileged_userns=0`. Without Bubblewrap or namespaces, coding-mode direct tools still work, plan-mode shell/codemode commands fail closed, and codemode is unavailable. See [Sandboxing](sandboxing.md).
- **Container defaults:** Docker's default seccomp/namespace profile often prevents Bubblewrap from creating namespaces. `dx doctor` reports this as `namespaces_denied`; run with a configuration that permits user namespaces or expect plan mode to fail closed.
- **Model selection:** there is no built-in default model and no cross-route automatic fallback. TUI launches can select a model from the catalog, but headless `dx run` requires `--model`, `DX_MODEL`, or `provider.model` (or a resumed session's saved model) and credentials for that route. See [Authentication](authentication.md) and [Commands](commands.md).
- **Packaging companion:** `install.sh`, Nix, and Docker ship both `dx` and `dx-codemode-worker`. `cargo install` and a plain `cargo build -p dx` produce only `dx`; codemode then reports a missing worker until you build and install the worker beside it, or disable it with `tools.disabled = ["codemode"]`.
- **Terminal:** the full-screen TUI requires stdin and stdout terminals. `dx run` works with redirected stdout/stderr and defaults tracing diagnostics to error level (startup configuration/trust/instruction/skill warnings still print directly). Image previews probe terminal graphics support and fall back to `halfblocks`; set `DX_IMAGE_PROTOCOL` to `kitty`, `sixel`, `iterm2`, or `halfblocks` to skip the probe and force a protocol.

## Install

### Prebuilt release

```bash
# Optional: DX_VERSION (default: latest), DX_INSTALL_DIR (default: ~/.local/bin)
curl -fsSL https://github.com/deathlesz/dioxide/releases/latest/download/install.sh | sh
```

The installer requires `sh`, `awk`, `curl`, `tar`, `sha256sum`, `uname`, and `mktemp`. It resolves the latest tag, downloads the matching `dx-<version>-<arch>-unknown-linux-gnu.tar.gz` and `SHA256SUMS` over HTTPS, requires exactly one matching checksum entry, verifies the checksum before extracting, validates both executables, tests the staged `dx --version`, and replaces the worker and `dx` with rollback if installing `dx` fails. It prints a note when `bwrap` is not on `PATH` or the install directory is not on `PATH`.

Installer regression checks: `sh tests/install.sh`.

### Nix

```bash
nix run github:deathlesz/dioxide
nix profile install github:deathlesz/dioxide
```

The flake packages `dx` with the companion worker and wraps it with fallback runtime tools (`bash`, `git`, `coreutils`, `bwrap`, `libnotify`). It supports `x86_64-linux` and `aarch64-linux`. For the NixOS/Home Manager modules, pinned skills, and checks rules, see [Nix](nix.md).

### Docker

```bash
docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
```

The image is published for `linux/amd64` and `linux/arm64`, runs against `/work`, and contains both executables. Docker's default namespace restrictions can prevent Bubblewrap from starting; plan mode and codemode then fail closed while direct tools remain usable.

### Cargo

```bash
cargo install --git https://github.com/deathlesz/dioxide dx
```

Requires Rust 1.90 or newer. This installs only `dx`; codemode needs the static worker below. All three frontends build by default; use `--no-default-features` for CLI-only and add `--features tui`, `headless`, or `acp` individually as needed. To build and install both from one checkout, install Rustup and your distro's musl tools (`musl-gcc`):

```bash
arch=$(uname -m)  # x86_64 or aarch64
gnu="$arch-unknown-linux-gnu"
musl="$arch-unknown-linux-musl"

rustup target add "$gnu" "$musl"

cc_key=$(printf '%s' "$musl" | tr '-' '_')
cargo_key=$(printf '%s' "$musl" | tr '[:lower:]-' '[:upper:]_')
export "CC_$cc_key=musl-gcc" "CARGO_TARGET_${cargo_key}_LINKER=rust-lld"
export "CARGO_TARGET_${cargo_key}_RUSTFLAGS=-C target-feature=+crt-static"

cargo build --release --locked -p dx --target "$gnu"
cargo build --release --locked -p dx-codemode-worker --target "$musl"

mkdir -p "$HOME/.local/bin"

install -m 755 "target/$musl/release/dx-codemode-worker" "$HOME/.local/bin/"
install -m 755 "target/$gnu/release/dx" "$HOME/.local/bin/"
```

The installer and Nix build recipes install the static worker beside `dx`; [README Development](../README.md#development) has the test-fixture build commands.

## Upgrading

Releases that shipped the `apply_patch` tool include it in older `tools.disabled` lists. Remove only `apply_patch` from those lists and keep every other denial; unknown non-MCP tool names still fail validation rather than being ignored.

Deleting or pruning sessions does not erase historical usage. `dx usage --rebuild` reconciles the ledger with surviving journals and keeps ledger-only records, so charges for deleted sessions remain.

## Verify the installation

```bash
dx --version
dx --version --verbose
dx doctor
```

`--version --verbose` prints the embedded revision (short Git commit or builder-supplied `DX_BUILD_REVISION`, such as the Nix source revision; `unknown` when unavailable), architecture, worker availability (path and reason if unusable), and sandbox availability without starting a session or touching configuration, sessions, or credentials. `dx doctor` prints the full diagnostic report; see [Troubleshooting](troubleshooting.md).
