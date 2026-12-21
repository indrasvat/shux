#!/bin/sh
# Lefthook sources this only in checkouts that have the pin.
LEFTHOOK_BIN=$(make -s --no-print-directory lefthook-path) || exit $?
export LEFTHOOK_BIN
