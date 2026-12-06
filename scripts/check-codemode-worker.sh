#!/bin/sh
# Validate the worker's artifact contract before packaging, not at runtime.
set -eu

die() {
    printf 'check-codemode-worker: %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 2 ] || die "usage: $0 <x86_64|aarch64> <executable>"
case "$1" in
    x86_64) machine='Advanced Micro Devices X86-64' ;;
    aarch64) machine='AArch64' ;;
    *) die "unsupported architecture: $1" ;;
esac

headers=$(LC_ALL=C readelf -hW -lW -dW -- "$2" 2>&1) || die "readelf failed: $2"
if ! printf '%s\n' "$headers" | LC_ALL=C awk -v machine="$machine" '
    /^ELF Header:$/ { count++ }
    /^[[:space:]]*Class:[[:space:]]+ELF64$/ { class = 1 }
    /^[[:space:]]*Data:.*little endian$/ { endian = 1 }
    /^[[:space:]]*Machine:/ {
        sub(/^[[:space:]]*Machine:[[:space:]]*/, "")
        if ($0 == machine) arch = 1
    }
    /^[[:space:]]*Type:[[:space:]]+(EXEC |DYN \(Position-Independent Executable)/ { executable = 1 }
    /^[[:space:]]+LOAD[[:space:]]/ { load = 1 }
    /^[[:space:]]+INTERP[[:space:]]|\(NEEDED\)|^readelf:|^File:/ { invalid = 1 }
    END { exit !(count == 1 && class && endian && arch && executable && load && !invalid) }
'; then
    die "expected a static 64-bit little-endian $1 executable: $2"
fi
