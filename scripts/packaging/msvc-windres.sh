#!/bin/bash
set -euo pipefail

# lld must merge the GPUI manifest and app icon as raw resources.
args=()
for arg in "$@"; do
    if [[ "$arg" == --output-format=coff ]]; then
        arg=--output-format=res
    fi
    args+=("$arg")
done
exec x86_64-w64-mingw32-windres "${args[@]}"
