#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

bin=$(make -s --no-print-directory lefthook-path)
exec "$bin" "$@"
