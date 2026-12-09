#!/bin/bash
set -euo pipefail

if [[ $# -eq 0 ]]; then
    set -- "${version_bump:-}"
fi
if python3 --version >/dev/null 2>&1; then
    python=python3
elif python --version >/dev/null 2>&1; then
    python=python
else
    printf 'Python 3 is required to update the project version.\n' >&2
    exit 1
fi

exec "$python" "$(dirname "$0")/up-version.py" "$@"
