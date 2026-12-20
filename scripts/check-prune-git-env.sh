#!/usr/bin/env bash
# Run the real fixtures under the same Git config inheritance as a push hook.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/shux-prune-git-env.XXXXXX")
work=$(cd "$work" && pwd -P)
trap 'rm -rf -- "$work"' EXIT
decoy="$work/decoy.git"

isolated() {
  env -i PATH="$PATH" TMPDIR="${TMPDIR:-/tmp}" GIT_CONFIG_NOSYSTEM=1 \
    GIT_CONFIG_GLOBAL=/dev/null GIT_ALLOW_PROTOCOL=file \
    GIT_CEILING_DIRECTORIES="${work%/*}" "$@"
}

with_decoy() {
  # shellcheck disable=SC2016 # Git expands the alias arguments in its child shell.
  isolated env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=remote.origin.pushurl GIT_CONFIG_VALUE_0="$decoy" \
    git -C "$work" -c "remote.origin.pushurl=$decoy" \
    -c 'alias.prune-fixture=!f() { cd "$1" && shift && exec "$@"; }; f' \
    prune-fixture "$PWD" "$@"
}

isolated git -c init.defaultBranch=main init --bare "$decoy"
if [[ "$(with_decoy git config --get remote.origin.pushurl)" != "$decoy" ]]; then
  echo '✗ the local decoy override did not reach the child Git process' >&2
  exit 1
fi
status=0
with_decoy "$@" "$root/scripts/prune-selftest.sh" | tee "$work/suite.log" || status=$?

refs=$(isolated git --git-dir="$decoy" for-each-ref --format='%(refname)')
if [[ -n "$refs" ]]; then
  printf '✗ inherited Git config redirected fixture pushes to the local decoy:\n%s\n' "$refs" >&2
  exit 1
fi
if ((status != 0)); then
  exit "$status"
fi
if ! grep -Eq '^✓ prune self-test: all [1-9][0-9]* mutants caught, each for its own reason$' "$work/suite.log"; then
  echo '✗ the prune self-test did not report running its mutation cases' >&2
  exit 1
fi
printf '✓ prune self-test kept all fixture refs out of the local decoy\n'
