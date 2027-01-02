# syntax=docker/dockerfile:1

# dx in a container: the release binary on Debian with the tools it shells
# out to. Mount a project at /work:
#
#   docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
#
# Plan mode needs Bubblewrap to create user namespaces, which Docker's default
# seccomp and AppArmor profiles block; dx then refuses plan-mode commands
# rather than running them unsandboxed.

# Base images are pinned by tag and digest: Rust 1.100.1 (the workspace's
# rust-version, also pinned in CI) on Debian trixie. Update the tag and digest
# together; `docker buildx imagetools inspect <image:tag>` prints the digest.

# cargo-chef splits the build so the dependency layer is keyed only by the
# manifests and Cargo.lock: a source edit reuses the cached dependencies.
FROM lukemathwalker/cargo-chef:0.1.79-rust-1.100.1-trixie@sha256:761e474e76551473eaee73408dae2b3c93752c9451a2b7ed654b15d3418f1b05 AS chef
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
RUN apt-get update \
    && apt-get install --yes --no-install-recommends musl-tools binutils \
    && rm -rf /var/lib/apt/lists/*
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --package dx --recipe-path recipe.json

COPY . .
RUN cargo build --release --locked --package dx \
    && ./target/release/dx --version

RUN arch=$(uname -m) \
    && target="$arch-unknown-linux-musl" \
    && cargo_env=$(printf '%s' "$target" | tr '[:lower:]-' '[:upper:]_') \
    && cc_env=$(printf '%s' "$target" | tr '-' '_') \
    && rustup target add "$target" \
    && env "CC_$cc_env=musl-gcc" "CARGO_TARGET_${cargo_env}_LINKER=rust-lld" \
        "CARGO_TARGET_${cargo_env}_RUSTFLAGS=-C target-feature=+crt-static" \
        cargo build --release --locked --package dx-codemode-worker --target "$target" \
    && worker="target/$target/release/dx-codemode-worker" \
    && headers=$(LC_ALL=C readelf -hlWd "$worker") \
    && case "$arch" in x86_64) machine=X86-64 ;; aarch64) machine=AArch64 ;; *) exit 1 ;; esac \
    && echo "$headers" | grep -q "Machine:.*$machine" \
    && ! echo "$headers" | grep -Eq 'INTERP|NEEDED' \
    && cp "$worker" target/release/dx-codemode-worker

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

LABEL org.opencontainers.image.description="A fast, personal Rust coding agent"

# bash runs the shell tool, git backs root discovery and worktrees, and
# bubblewrap is the planning sandbox. ca-certificates is for Git over HTTPS;
# dx itself uses bundled roots.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        bash \
        bubblewrap \
        ca-certificates \
        git \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --uid 1000 --shell /bin/bash dx

COPY --from=builder /src/target/release/dx /src/target/release/dx-codemode-worker /usr/local/bin/

USER dx
WORKDIR /work

# The documented /work mount is owned by another UID on most hosts.
RUN git config --global --add safe.directory /work

ENTRYPOINT ["dx"]
