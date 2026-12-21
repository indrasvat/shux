#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck disable=SC1091 # the shared pin file contains only assignments
source scripts/check-tool-versions.mk
bin=$1
rustup_bin=$2
rust=$(awk -F '"' '/^channel = / {print $2}' rust-toolchain.toml)

require_path() {
    local tool=$1 expected=$2 actual
    actual=$(command -v "$tool")
    if [[ $actual != "$expected" ]]; then
        printf '%s resolved to %s, expected %s\n' "$tool" "$actual" "$expected" >&2
        exit 1
    fi
}

require_version() {
    local actual=$1 expected=$2
    if [[ $actual != "$expected" ]]; then
        printf 'Expected %s, got %s\n' "$expected" "$actual" >&2
        exit 1
    fi
}

for tool in cargo-nextest cargo-deny ast-grep shellcheck uv python3; do
    require_path "$tool" "$bin/$tool"
done
require_path cargo "$rustup_bin/cargo"
require_path rustc "$rustup_bin/rustc"
require_version "$(rustc --version | awk '{print $2}')" "$rust"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/bin"
printf '#!/bin/sh\nprintf "cargo-nextest decoy\\n"\nexit 97\n' >"$scratch/bin/cargo-nextest"
chmod +x "$scratch/bin/cargo-nextest"
nextest=$(make --no-print-directory -s CARGO_HOME="$scratch" cargo-nextest-version)
require_version "$(awk 'NR == 1 {print $2}' <<<"$nextest")" "$NEXTEST_VERSION"
require_version "$(cargo-deny --version | awk '{print $2}')" "$DENY_VERSION"
require_version "$(ast-grep --version | awk '{print $2}')" "$AST_GREP_VERSION"
require_version "$(shellcheck --version | awk '/^version:/ {print $2}')" "${SHELLCHECK_VERSION#v}"
require_version "$(uv --version | awk '{print $2}')" "$UV_VERSION"
require_version "$(python3 --version | awk '{print $2}')" "$PYTHON_VERSION"
printf 'Tool provenance OK (Rust %s)\n' "$rust"
