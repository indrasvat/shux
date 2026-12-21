#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck disable=SC1091 # the shared pin file contains only assignments
source scripts/check-tool-versions.mk

tool=$1
bin=$2
os=$(uname -s)
case "$(uname -m)" in
  arm64|aarch64) arch=aarch64 ;;
  amd64|x86_64) arch=x86_64 ;;
  *) printf 'Unsupported architecture for %s\n' "$tool" >&2; exit 1 ;;
esac
case "$os" in
  Darwin) triple="$arch-apple-darwin"; nextest=universal-apple-darwin; shell_os=darwin ;;
  Linux) triple="$arch-unknown-linux-musl"; nextest="$triple"; shell_os=linux ;;
  *) printf 'Unsupported OS for %s: %s\n' "$tool" "$os" >&2; exit 1 ;;
esac
case "$tool" in
  cargo-nextest)
    tag="cargo-nextest-$NEXTEST_VERSION"
    url="https://github.com/nextest-rs/nextest/releases/download/$tag/$tag-$nextest.tar.gz"
    member=cargo-nextest
    ;;
  cargo-deny)
    archive="cargo-deny-$DENY_VERSION-$triple"
    url="https://github.com/EmbarkStudios/cargo-deny/releases/download/$DENY_VERSION/$archive.tar.gz"
    member="$archive/cargo-deny"
    ;;
  ast-grep)
    if [[ $os == Linux ]]; then triple="$arch-unknown-linux-gnu"; fi
    url="https://github.com/ast-grep/ast-grep/releases/download/$AST_GREP_VERSION/app-$triple.zip"
    member=ast-grep
    ;;
  shellcheck)
    archive="shellcheck-$SHELLCHECK_VERSION"
    url="https://github.com/koalaman/shellcheck/releases/download/$SHELLCHECK_VERSION/$archive.$shell_os.$arch.tar.gz"
    member="$archive/shellcheck"
    ;;
  cargo-llvm-cov)
    if [[ $os == Linux ]]; then triple="$arch-unknown-linux-gnu"; fi
    archive="cargo-llvm-cov-$triple"
    url="https://github.com/taiki-e/cargo-llvm-cov/releases/download/v$LLVM_COV_VERSION/$archive.tar.gz"
    member=cargo-llvm-cov
    ;;
  lefthook)
    case "$os/$arch" in
      Darwin/aarch64) platform=MacOS_arm64 ;;
      Darwin/x86_64) platform=MacOS_x86_64 ;;
      Linux/*) platform="Linux_$arch" ;;
    esac
    url="https://github.com/evilmartians/lefthook/releases/download/v$LEFTHOOK_VERSION/lefthook_${LEFTHOOK_VERSION}_$platform"
    ;;
  uv)
    if [[ $os == Linux ]]; then triple="$arch-unknown-linux-gnu"; fi
    url="https://github.com/astral-sh/uv/releases/download/$UV_VERSION/uv-$triple.tar.gz"
    member="uv-$triple/uv"
    ;;
  *) printf 'Unknown check tool: %s\n' "$tool" >&2; exit 1 ;;
esac

mkdir -p "$(dirname "$bin")"
tmp=$(mktemp -d "$bin.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
printf 'Installing %s from %s\n' "$tool" "$url" >&2
key=${url#*/releases/download/}
sha=$(awk -v key="$key" '$2 == key {print $1}' scripts/check-tool-sha256.txt)
if [[ -z $sha ]]; then
  printf 'Missing checksum for %s\n' "$key" >&2
  exit 1
fi
curl --fail --silent --show-error --location --retry 3 "$url" -o "$tmp/archive"
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s  %s\n' "$sha" "$tmp/archive" | sha256sum -c - >&2
else
  printf '%s  %s\n' "$sha" "$tmp/archive" | shasum -a 256 -c - >&2
fi
case "$url" in
  *.zip) unzip -p "$tmp/archive" "$member" >"$tmp/$tool" ;;
  *.tar.gz) tar -xzOf "$tmp/archive" "$member" >"$tmp/$tool" ;;
  *) mv "$tmp/archive" "$tmp/$tool" ;;
esac
chmod 755 "$tmp/$tool"
mv -f "$tmp/$tool" "$bin"
