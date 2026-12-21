#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
make tools-pin-check coverage-tools-path hooks build

echo ""
echo "=== Setup complete! ==="
echo "Run 'make check' to verify everything works."
