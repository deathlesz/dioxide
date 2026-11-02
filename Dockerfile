# syntax=docker/dockerfile:1

# dx in a container: the release binary on Debian with the tools it shells
# out to. Mount a project at /work:
#
#   docker run --rm -it -v "$PWD:/work" -e OPENROUTER_API_KEY ghcr.io/deathlesz/dioxide
#
# Plan mode needs Bubblewrap to create user namespaces, which Docker's default
# seccomp and AppArmor profiles block; dx then refuses plan-mode commands
# rather than running them unsandboxed.

# Base images are pinned by tag and digest: Rust 1.90.0 (the workspace's
# rust-version, also pinned in CI) on Debian trixie. Update the tag and digest
# together; `docker buildx imagetools inspect <image:tag>` prints the digest.

# cargo-chef splits the build so the dependency layer is keyed only by the
# manifests and Cargo.lock: a source edit reuses the cached dependencies.
FROM lukemathwalker/cargo-chef:0.1.73-rust-1.90.0-trixie@sha256:079796cce6140c63cb92072aed233bfa4859a4384d3ecf02ea53626e1ad6bcfd AS chef
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --package dx --recipe-path recipe.json

COPY . .
RUN cargo build --release --locked --package dx \
    && ./target/release/dx --version

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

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

COPY --from=builder /src/target/release/dx /usr/local/bin/dx

USER dx
WORKDIR /work

# Mounted projects are owned by another UID on most hosts.
RUN git config --global --add safe.directory '*'

ENTRYPOINT ["dx"]
