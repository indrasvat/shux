#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
project="$tmp/project"
mkdir -p "$tmp/path" "$tmp/rustup/bin" "$project/scripts"
cp "${1:-.}/Makefile" "${1:-.}/Cargo.toml" "${1:-.}/rust-toolchain.toml" "$project/"
cp scripts/check-tool-versions.mk "$project/scripts/"

# shellcheck disable=SC1091 # the shared pin file contains only assignments
source scripts/check-tool-versions.mk
bin="$project/.local/check-tools/$NEXTEST_VERSION-$DENY_VERSION-$AST_GREP_VERSION-$SHELLCHECK_VERSION-$LLVM_COV_VERSION-$LEFTHOOK_VERSION-$UV_VERSION-$PYTHON_VERSION"
mkdir -p "$bin"
export PIN_TEST_LOG="$tmp/tools.log"
export EXPECTED_RUST
EXPECTED_RUST=$(awk -F '"' '/^channel = / {print $2}' "$project/rust-toolchain.toml")
: >"$PIN_TEST_LOG"

for tool in cargo shellcheck cargo-deny; do
  # shellcheck disable=SC2016 # variables expand when the stub runs
  printf '#!/bin/sh\nprintf "PATH: %%s\\n" "${0##*/}" >>"$PIN_TEST_LOG"\nexit 97\n' >"$tmp/path/$tool"
  chmod +x "$tmp/path/$tool"
done
printf '#!/bin/sh\n' >"$tmp/rustup/bin/rustup"
# shellcheck disable=SC2016 # variables expand when the stub runs
printf '#!/bin/sh\ntest "$RUSTUP_TOOLCHAIN" = "$EXPECTED_RUST" || exit 1\nprintf "pinned: cargo %%s\\n" "$*" >>"$PIN_TEST_LOG"\n' >"$tmp/rustup/bin/cargo"
for tool in shellcheck cargo-deny; do
  # shellcheck disable=SC2016 # variables expand when the stub runs
  printf '#!/bin/sh\nprintf "pinned: %%s %%s\\n" "${0##*/}" "$*" >>"$PIN_TEST_LOG"\n' >"$bin/$tool"
done
chmod +x "$tmp/rustup/bin/rustup" "$tmp/rustup/bin/cargo" "$bin/"*
# shellcheck disable=SC2016 # variables expand when the stub runs
printf '"$1" probe.sh\n' >"$project/scripts/check-shell.sh"

status=0
env -u MAKEFLAGS -u MFLAGS PATH="$tmp/path:$PATH" CARGO_HOME="$tmp/rustup" RUSTUP_TOOLCHAIN=stable \
  make --no-print-directory -C "$project" fmt-check shellcheck deny || status=$?
if grep '^PATH:' "$PIN_TEST_LOG"; then
  printf 'A check tool ran from PATH.\n' >&2
  exit 1
fi
test "$status" -eq 0
for call in 'cargo fmt --all -- --check' 'shellcheck probe.sh' 'cargo-deny --log-level warn'; do
  grep -Fq "pinned: $call" "$PIN_TEST_LOG" || { printf 'Missing pinned invocation: %s\n' "$call" >&2; exit 1; }
done
printf 'Check recipes bypass the ambient tools.\n'
