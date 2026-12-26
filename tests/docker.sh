#!/bin/sh
# Regression checks for Docker build context and container Git trust.
# Run from the repository root: sh tests/docker.sh
#
# Requires Docker and a local ghcr.io/deathlesz/dioxide:edge image. Checks:
# - nested .env and .dx files are ignored by Git and excluded from the Docker
#   build context while required build inputs still enter it (D1)
# - the image trusts /work without disabling Git's ownership checks for every
#   other repository (D9)
set -eu

git check-ignore -q crates/dx/.env
git check-ignore -q crates/dx/.dx/config.toml

tmp=$(mktemp -d "$PWD/.docker-test.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT

# Build a minimal context with sentinel secrets at several depths, then inspect
# what Docker actually copies.
context=$tmp/context
mkdir -p "$context/crates/dx/src" "$context/crates/dx-codemode-worker/src"
cp .dockerignore "$context/"

touch "$context/Cargo.toml" "$context/Cargo.lock" \
    "$context/crates/dx/Cargo.toml" \
    "$context/crates/dx/src/main.rs" \
    "$context/crates/dx-codemode-worker/src/bridge.js"

for path in "$context" "$context/crates/dx" "$context/crates/dx/src"; do
    mkdir "$path/.dx"
    touch "$path/.env" "$path/.dx/local.rs"
done

printf 'FROM scratch\nCOPY . /\n' > "$context/Dockerfile"
docker build --network=none --output "type=local,dest=$tmp/out" "$context"

for path in Cargo.toml Cargo.lock crates/dx/Cargo.toml \
    crates/dx/src/main.rs crates/dx-codemode-worker/src/bridge.js; do
    test -f "$tmp/out/$path"
done
test -z "$(find "$tmp/out" \( -name .env -o -name .dx \) -print)"

# Run the image's safe.directory setting against one trusted /work checkout and
# one unrelated repository owned by a different UID.
for repo in work other; do
    git init -q "$tmp/$repo"
done
trust=$(sed -n 's/^RUN \(git config .*safe.directory .*\)$/\1/p' Dockerfile)
docker run --rm --pull=never --network=none --entrypoint sh --user 12345:12345 -e HOME=/tmp \
    -v "$tmp/work:/work:ro" -v "$tmp/other:/other:ro" ghcr.io/deathlesz/dioxide:edge -ec '
    eval "$1"
    dx --version
    git -C /work rev-parse --show-toplevel
    if git -C /other rev-parse --show-toplevel 2>/tmp/error; then exit 1; fi
    grep -q "dubious ownership" /tmp/error
' sh "$trust"
