#!/usr/bin/env bash
# install.sh end to end, offline: a local release, stand-ins for curl and npx,
# and a PATH holding only the tools the installer needs. Without --no-skill a
# skill that does not install fails the installer; the shux skill is asked for
# by name, globally.
# Usage: install-skill-selftest.sh [installer]   (default: the repo's install.sh)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALLER="${1:-$ROOT/install.sh}"
[[ -f "$INSTALLER" ]] || { printf '\033[31m✗ no installer at %s\033[0m\n' "$INSTALLER"; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/sys" "$work/release" "$work/home"

# The tools the installer runs, and nothing else: no npx unless a case adds it.
for tool in sh awk head sed tar gzip uname mkdir install cat rm mktemp chmod basename tr xattr shasum sha256sum; do
    if p="$(command -v "$tool")"; then ln -s "$p" "$work/sys/$tool"; fi
done
cat > "$work/sys/curl" <<'EOF'
#!/bin/sh
# curl -fSL -o DEST URL, served from the local release directory.
while [ $# -gt 0 ]; do case "$1" in -o) dest="$2"; shift 2 ;; -*) shift ;; *) url="$1"; shift ;; esac; done
src="$FAKE_RELEASE/$(basename "$url")"
[ -f "$src" ] || { echo "curl: (22) 404 $url" >&2; exit 22; }
cat "$src" > "$dest"
EOF
chmod +x "$work/sys/curl"

# A release for every platform the installer maps to.
for os in darwin linux; do
    for arch in x86_64 aarch64; do
        name="shux-v0.0.1-$arch-$os"
        mkdir -p "$work/pkg/$name"
        printf '#!/bin/sh\necho "shux 0.0.1"\n' > "$work/pkg/$name/shux"
        chmod +x "$work/pkg/$name/shux"
        tar -czf "$work/release/$name.tar.gz" -C "$work/pkg" "$name"
        (cd "$work/release" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
    done
done

npx_stub() { # $1: exit code
    mkdir -p "$work/npx"
    cat > "$work/npx/npx" <<EOF
#!/bin/sh
for a in "\$@"; do printf '%s\n' "\$a"; done > "$work/args"
[ "$1" = 0 ] || echo "No matching skills found for: shux"
exit $1
EOF
    chmod +x "$work/npx/npx"
}

# install [npx exit code|none] [installer args...]: sets status, out, args.
install() {
    local npx="$1"
    shift
    rm -rf "$work/dest" "$work/npx" "$work/args"
    local path="$work/sys"
    if [[ "$npx" != none ]]; then
        npx_stub "$npx"
        path="$work/npx:$path"
    fi
    status=0
    env -i HOME="$work/home" PATH="$path" NO_COLOR=1 FAKE_RELEASE="$work/release" TMPDIR="$work" \
        sh "$INSTALLER" --version v0.0.1 --dir "$work/dest" "$@" > "$work/out" 2>&1 || status=$?
    out="$(cat "$work/out")"
    args="$(cat "$work/args" 2>/dev/null || true)"
}

fail=0
ok()  { printf '  \033[32m✓\033[0m %s\n' "$1"; }
bad() { printf '  \033[31m✗\033[0m %s\n%s\n' "$1" "      ${out//$'\n'/$'\n'      }"; fail=1; }
binary_in() { [[ -x "$work/dest/shux" ]]; }

printf '\033[34m▶ install.sh end to end, offline (%s)\033[0m\n' "${INSTALLER#"$ROOT"/}"

install 0
want=$'--yes\nskills\nadd\nindrasvat/shux\n--skill\nshux\n--global\n--yes'
if [[ $status -eq 0 ]] && binary_in && [[ "$args" == "$want" ]]; then
    ok "a good install exits 0, and asks npx for exactly: skills add indrasvat/shux --skill shux --global --yes"
else
    bad "a good install must exit 0 with npx asked for --skill shux --global (exit $status, args: ${args//$'\n'/ })"
fi

install 1
if [[ $status -ne 0 ]] && binary_in && [[ "$out" == *"is installed in"*"agent skill is not"* \
    && "$out" == *"No matching skills found for: shux"* ]]; then
    ok "a failed skill install exits non-zero, says the binary is in, and shows npx's output"
else
    bad "a failed skill install must exit non-zero and say so (exit $status)"
fi

install none
if [[ $status -ne 0 ]] && binary_in && [[ "$out" == *"npx was not found"*"--no-skill"* ]]; then
    ok "no npx exits non-zero and names --no-skill"
else
    bad "no npx must exit non-zero and name --no-skill (exit $status)"
fi

install none --no-skill
if [[ $status -eq 0 ]] && binary_in && [[ -z "$args" ]]; then
    ok "--no-skill installs the binary alone and exits 0"
else
    bad "--no-skill must install the binary and exit 0 (exit $status)"
fi

echo
if [[ $fail -eq 0 ]]; then
    printf '\033[32m✓ install.sh installs, and fails loudly when the skill does not\033[0m\n'
else
    printf '\033[31m✗ install.sh skill step is wrong\033[0m\n'
fi
exit $fail
