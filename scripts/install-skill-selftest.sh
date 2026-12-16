#!/usr/bin/env bash
# The installer's agent-skill step, against a stand-in npx: it asks for the
# shux skill by name, and an install that fails fails the installer, loudly.
# Usage: install-skill-selftest.sh [installer]   (default: the repo's install.sh)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALLER="$(cd "$(dirname "${1:-$ROOT/install.sh}")" && pwd)/$(basename "${1:-$ROOT/install.sh}")"
[[ -f "$INSTALLER" ]] || { printf '\033[31m✗ no installer at %s\033[0m\n' "$INSTALLER"; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat > "$work/bin/npx" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" > "$FAKE_NPX_ARGS"
[ "$FAKE_NPX_EXIT" = 0 ] || echo "No matching skills found for: shux"
exit "$FAKE_NPX_EXIT"
EOF
chmod +x "$work/bin/npx"

fail=0
ok()  { printf '  \033[32m✓\033[0m %s\n' "$1"; }
bad() { printf '  \033[31m✗\033[0m %s\n' "$1"; fail=1; }

# Runs the installer's skill step; $1 is npx's exit code, $2 INSTALL_SKILL.
# Sets `status`, `out`, `args`.
skill_step() {
    rm -f "$work/args"
    status=0
    PATH="$work/bin:$PATH" FAKE_NPX_EXIT="$1" FAKE_NPX_ARGS="$work/args" \
        SHUX_INSTALL_SOURCE_ONLY=1 NO_COLOR=1 \
        sh -c '. "$1"; setup_colors; INSTALL_SKILL=$2; VERSION=v0.0.0 INSTALL_DIR=$3/dest tmpdir=$3; install_skill' \
        _ "$INSTALLER" "$2" "$work" > "$work/out" 2>&1 || status=$?
    out="$(cat "$work/out")"
    args="$(cat "$work/args" 2>/dev/null || true)"
}

printf '\033[34m▶ installer: agent skill step (%s)\033[0m\n' "${INSTALLER#"$ROOT"/}"

skill_step 1 1
if [[ $status -ne 0 && "$out" == *"is installed in"*"agent skill is not"* \
    && "$out" == *"No matching skills found for: shux"* ]]; then
    ok "a failed skill install fails the installer, says the binary is in, and shows npx's output"
else
    bad "a failed skill install must exit non-zero and say so (exit $status): $out"
fi

skill_step 0 1
if [[ $status -eq 0 && "$args" == *"skills add indrasvat/shux --skill shux "* ]]; then
    ok "the shux skill is asked for by name, so a skipped one is a failure"
else
    bad "npx must be asked for --skill shux (exit $status, args: $args)"
fi

skill_step 1 0
if [[ $status -eq 0 && -z "$args" ]]; then
    ok "--no-skill runs no npx and exits 0"
else
    bad "--no-skill must not run npx (exit $status, args: $args)"
fi

echo
if [[ $fail -eq 0 ]]; then
    printf '\033[32m✓ the installer'"'"'s skill step fails loudly\033[0m\n'
else
    printf '\033[31m✗ the installer'"'"'s skill step is wrong\033[0m\n'
fi
exit $fail
