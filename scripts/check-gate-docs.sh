#!/usr/bin/env bash
# Assert `skills/shux/references/gate.md` has not drifted from the shipped gate
# surface, and that THIRD-PARTY-NOTICES carries the required attribution.
#
# Docs drift silently: a reference can name a TOML key the parser rejects (a real
# bug found on task 084 — `masks` vs `mask`, which fails a run with exit 2) and no
# test notices, because no test reads the doc. This check reads both sides.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DOC="$ROOT/skills/shux/references/gate.md"
SCENARIO_RS="$ROOT/crates/shux/src/gate/scenario.rs"
STATUS_RS="$ROOT/crates/shux/src/gate/vocab.rs"
NOTICES="$ROOT/THIRD-PARTY-NOTICES"
# Every skill doc that teaches the gate. The grammar checks below key off gate.md (it is
# the reference), but the "wrong claim" checks must sweep ALL of them: task 085 fixed the
# "review a fresh baseline with `gate review`" claim in gate.md and missed the identical
# claim in the example, because the check only ever read one file.
GATE_DOCS=(
  "$ROOT/skills/shux/references/gate.md"
  "$ROOT/skills/shux/references/scenarios.md"
  "$ROOT/skills/shux/examples/headless-tui-test.md"
)

fail=0
err() { printf '  \033[31m✗\033[0m %s\n' "$1"; fail=1; }
ok()  { printf '  \033[32m✓\033[0m %s\n' "$1"; }

# grep that tolerates no-match under `set -e`. ONLY for capturing output — never in
# an `if`, because the `|| true` would make the condition unconditionally true.
sgrep() { grep "$@" || true; }

for f in "$DOC" "$SCENARIO_RS" "$STATUS_RS" "$NOTICES"; do
  [[ -f "$f" ]] || { err "missing required file: ${f#"$ROOT"/}"; exit 1; }
done

printf '\033[34m▶ gate doc drift\033[0m\n'

# ── 1. Step actions ──────────────────────────────────────────────────────────
# Truth: the `action()` match arms. Doc: backticked tokens in the Steps table's
# first column, which starts after the `| Action | Fields |` header.
shipped_actions=$(
  sed -n '/fn action(&self)/,/^    }$/p' "$SCENARIO_RS" \
    | sgrep -o '=> "[a-z_]*"' | sed 's/=> "//; s/"//' | sort -u
)
doc_actions=$(
  sed -n '/^| Action | Fields |/,/^$/p' "$DOC" \
    | sgrep '^| `' | sed 's/^| //; s/ *|.*//' \
    | tr -d '`' | tr '/' '\n' | tr -d ' ' | sgrep -v '^$' | sort -u
)
if [[ "$shipped_actions" == "$doc_actions" ]]; then
  ok "step actions match ($(echo "$shipped_actions" | wc -l | tr -d ' ') actions)"
else
  err "step actions drifted between gate.md and Step::action()"
  { diff <(echo "$shipped_actions") <(echo "$doc_actions") || true; } \
    | sed 's/^</    only in code: /; s/^>/    only in doc:  /' | sgrep -E 'only in'
fi

# ── 2. Exit codes ────────────────────────────────────────────────────────────
# Truth: the distinct codes GateStatus::exit_code() can return.
shipped_codes=$(
  sed -n '/pub fn exit_code(self)/,/^    }$/p' "$STATUS_RS" \
    | sgrep -oE '=> [0-9]+,' | sgrep -oE '[0-9]+' | sort -un
)
doc_codes=$(
  sed -n '/^| Code | Meaning |/,/^$/p' "$DOC" \
    | sgrep -E '^\| [0-9]+ \|' | awk -F'|' '{gsub(/ /,"",$2); print $2}' | sort -un
)
# The doc must cover every STATUS code, plus 4 — which no status produces but the CLI
# emits for an I/O failure, so a reader keying CI on exit codes has to know about it.
expected_doc_codes=$(printf '%s\n4\n' "$shipped_codes" | sort -un)
if [[ "$expected_doc_codes" == "$doc_codes" ]]; then
  ok "exit codes match ($(echo "$doc_codes" | tr '\n' ' ' | sed 's/ $//'), incl. CLI-level 4)"
else
  err "exit-code table drifted from GateStatus::exit_code() + the CLI-level 4"
  { diff <(echo "$expected_doc_codes") <(echo "$doc_codes") || true; } \
    | sed 's/^</    missing from doc: /; s/^>/    extra in doc:     /' | sgrep -E 'in doc'
fi

# Exit 4 is reserved for CLI-level I/O and must never appear as a status code.
if grep -qx 4 <<<"$shipped_codes"; then
  err "GateStatus::exit_code() returns the reserved CLI code 4"
else
  ok "exit 4 stays reserved for CLI-level I/O errors"
fi

# ── 3. Scenario TOML keys ────────────────────────────────────────────────────
# Truth: the field names on the Raw* deserialization structs. Every backticked
# token in the doc that looks like a scenario key must be one the parser accepts.
# This is the check that would have caught `masks` (parser: `mask`).
raw_keys=$(
  sed -n '/^struct Raw/,/^}/p' "$SCENARIO_RS" \
    | sgrep -oE '^ *(pub )?[a-z_]+:' | tr -d ' :' | sed 's/^pub//' | sort -u
)
# Keys the doc is allowed to name because the parser genuinely accepts them.
for key in mask steps env terminal cwd command name description deadline_ms; do
  in_parser=no; in_doc=no
  grep -qx "$key" <<<"$raw_keys" && in_parser=yes
  # The doc must actually TEACH the key — otherwise an emptied gate.md sails past this
  # section, which is exactly the vacuous pass a gate must never have.
  grep -qE "^[[:space:]]*\\[{0,2}${key}\\b|\\\`${key}\\\`" "$DOC" && in_doc=yes
  if [[ "$in_parser" == yes && "$in_doc" == yes ]]; then
    ok "scenario key \`$key\`: documented and accepted by the parser"
  elif [[ "$in_parser" != yes ]]; then
    err "gate.md documents scenario key \`$key\` but no Raw* struct accepts it"
  else
    err "the parser accepts scenario key \`$key\` but gate.md never documents it"
  fi
done
# The specific 084 regression: the plural must never come back as a USABLE key — either
# as a TOML assignment, a `[[…masks]]` table, or a field named in the steps table. Prose
# that warns readers off `masks` is fine and must not trip this.
masks_pat='masks *=|\[\[[^]]*masks|^\|.*masks'
if grep -qE "$masks_pat" "$DOC"; then
  err "gate.md presents \`masks\` as a key; the parser's key is \`mask\` (exit 2 if copied)"
  grep -nE "$masks_pat" "$DOC" | sed 's/^/      /'
else
  ok "gate.md uses \`mask\`, not the rejected \`masks\`"
fi

# ── 3b. Verb-usage traps proved by hand on task 085 ──────────────────────────
# `gate init` takes a NAME (one path component) and appends `.toml`. Documenting
# `gate init scenario.toml` makes a reader create `scenario.toml.toml`.
if grep -qE 'gate init [^ ]*\.toml' "$DOC"; then
  err "gate.md shows \`gate init <file>.toml\`; init takes a NAME and appends .toml"
else
  ok "gate.md uses \`gate init <name>\`, not a .toml path"
fi

# Claims that must not appear in ANY gate doc, checked across all of them.
for d in "${GATE_DOCS[@]}"; do
  [[ -f "$d" ]] || { err "missing gate doc: ${d#"$ROOT"/}"; continue; }
  rel="${d#"$ROOT"/}"
  # A pattern kill is unreliable (the runtime dir is not in the daemon's argv) and
  # destructive to other checkouts. `shux daemon stop` is exact.
  # A doc that WARNS against pkill is doing the right thing; only flag a recommendation.
  if grep -nE 'pkill|killall' "$d" | grep -ivE 'never|do not|don.t|instead of|rather than' >/dev/null; then
    err "$rel recommends pattern-killing; teach \`shux daemon stop\`"
    grep -nE 'pkill|killall' "$d" | grep -ivE 'never|do not|don.t|instead of|rather than' | sed 's/^/      /'
  else
    ok "$rel does not recommend pattern-killing daemons"
  fi
  # `gate review` steps through CHANGED frames; it shows nothing on a fresh baseline, and
  # a cell-tier golden has no PNG to open. Telling a first-timer otherwise sends them to a
  # tool that cannot do the job (085 QA P1).
  if grep -qiE 'gate review .*(fresh|first|new) baseline|review the PNGs|Open them before committing' "$d"; then
    err "$rel tells the reader to review a FRESH baseline with \`gate review\` / open PNGs"
  else
    ok "$rel does not misdescribe reviewing a fresh cell-tier baseline"
  fi
done

# ── 4. Attribution (task 085 Testing Matrix L1) ───────────────────────────────
printf '\033[34m▶ attribution\033[0m\n'
if grep -q 'Apache-2.0\|Apache License 2.0' "$NOTICES"; then
  ok "THIRD-PARTY-NOTICES names Apache-2.0"
else
  err "THIRD-PARTY-NOTICES does not name Apache-2.0"
fi
while IFS='|' read -r label pattern; do
  if grep -qiE "$pattern" "$NOTICES"; then
    ok "attribution covers: $label"
  else
    err "attribution missing the adapted item: $label"
  fi
done <<'ITEMS'
report/xfail schema shape + exit policy|xfail schema shape and exit policy
`action:` scenario envelope|action.*-tagged scenario envelope
skip-if-default capture discipline|skip-if-default capture discipline
condition-hold settle|condition-hold settle
cast serializer|cast.{0,3} serializer
ITEMS

echo
if [[ $fail -eq 0 ]]; then
  printf '\033[32m✓ gate docs match the shipped surface\033[0m\n'
else
  printf '\033[31m✗ gate doc drift detected\033[0m\n'
fi
exit $fail
