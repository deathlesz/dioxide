#!/bin/sh
# Offline release and upgrade checks. Run from the repository root.
set -eu
installer=$PWD/install.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export DX_INSTALL_DIR="$tmp/bin" DX_VERSION=1.0.0
prefix="dx-$DX_VERSION-$(uname -m)-unknown-linux-gnu"
asset=$prefix.tar.gz
mkdir bin mocks "$prefix"
cat > mocks/curl <<'SH'
#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
cp "${3##*/}" "$2"
case $2 in *.tar.gz) cp backup "$2.backup" ;; esac
SH
export REAL_MV="$(command -v mv)"
cat > mocks/mv <<'SH'
#!/bin/sh
for dest do :; done
if [ "${scenario#fresh-}" = move ] && [ "$dest" = "$DX_INSTALL_DIR/dx" ]; then exit 1; fi
exec "$REAL_MV" "$@"
SH
chmod +x mocks/*
export PATH="$tmp/mocks:$PATH" scenario
printf '#!/bin/sh\n[ "$1" = --version ] && [ "$scenario" != startup ] && echo dx\n' > "$prefix/dx"
echo new > "$prefix/dx-codemode-worker"
chmod +x "$prefix"/*
tar -czf "$asset" "$prefix"
echo unrelated > backup
record=$(sha256sum "$asset")
failed=0
for scenario in missing suffix duplicate mismatch startup move fresh-move success; do
    echo old > bin/dx
    echo old > bin/dx-codemode-worker
    if [ "$scenario" = fresh-move ]; then rm bin/dx bin/dx-codemode-worker; fi
    case $scenario in
        missing) sha256sum backup ;;
        suffix) sha256sum backup | sed "s/backup$/$asset.backup/" ;;
        duplicate) printf '%s\n' "$record" "$record" ;;
        mismatch) sha256sum backup | sed "s/backup$/$asset/" ;;
        *) echo "$record" ;;
    esac > SHA256SUMS
    status=0
    sh "$installer" > log 2>&1 || status=$?
    if [ "$scenario" = success ]; then
        [ "$status" = 0 ] && cmp bin/dx "$prefix/dx" && cmp bin/dx-codemode-worker "$prefix/dx-codemode-worker" && continue
    elif [ "$scenario" = fresh-move ]; then
        [ "$status" != 0 ] && [ ! -e bin/dx ] && [ ! -e bin/dx-codemode-worker ] && continue
    else
        [ "$status" != 0 ] && [ "$(cat bin/dx)" = old ] && [ "$(cat bin/dx-codemode-worker)" = old ] && continue
    fi
    echo "failed: $scenario" >&2
    cat log >&2
    failed=1
done
exit "$failed"
