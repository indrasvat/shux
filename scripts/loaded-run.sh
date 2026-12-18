#!/usr/bin/env bash
# Source this at a heavy runner's entry point, then call loaded_run.

loaded_run() {
    local entry="${BASH_SOURCE[1]}" helper="${BASH_SOURCE[0]}"
    [[ "$entry" == /* ]] || entry="$PWD/$entry"
    if [[ "${SHUX_LOADED_RUN_ENTRY:-}" == "$entry" ]]; then
        unset SHUX_LOADED_RUN_ENTRY
        return
    fi
    local options=()
    while [[ "$1" != -- ]]; do options+=("$1"); shift; done
    shift
    exec python3 "${helper%.sh}.py" --entry "$entry" ${options[@]+"${options[@]}"} -- "$BASH" "$entry" "$@"
}
