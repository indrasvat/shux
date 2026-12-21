#!/usr/bin/env bash
set -euo pipefail

# Keep GitHub's Homebrew rustup and its proxy shims out of the job.
export CARGO_HOME="$RUNNER_TEMP/cargo"
export RUSTUP_HOME="$RUNNER_TEMP/rustup"
curl --proto '=https' --tlsv1.2 --retry 10 --retry-connrefused \
  -fsSL https://sh.rustup.rs \
  | sh -s -- -y --profile minimal --default-toolchain none --no-modify-path
printf 'CARGO_HOME=%s\nRUSTUP_HOME=%s\n' "$CARGO_HOME" "$RUSTUP_HOME" >>"$GITHUB_ENV"
printf '%s/bin\n' "$CARGO_HOME" >>"$GITHUB_PATH"
