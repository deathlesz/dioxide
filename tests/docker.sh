#!/bin/sh
# Offline checks from the repository root; requires a local dx image.
set -eu
git check-ignore -q crates/dx/.env
git check-ignore -q crates/dx/.dx/config.toml
tmp=$(mktemp -d "$PWD/.docker-test.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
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
