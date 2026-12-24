#!/bin/sh
# repaint.sh — gate fixture: self-animating IDENTICAL repainter (task 083).
#
# `repaint.sh <TEXT>` repaints row 10 with a byte-IDENTICAL `<TEXT>` line every ~25ms
# until its pane closes. The presented FRAME HASH is constant (each repaint is
# identical) while `content_revision` bumps per repaint (§4.2 is value-independent), so
# quiet-mode `wait-settled` never quiets (times out) but `--stable-frames`/`--hold-ms`
# settle. Parameterizing the text lets one fixture mint a golden AND (with a different
# TEXT via `-- argv` override) render a stable-but-WRONG frame for the retry test.
#
# Self-animating (an inline `sleep`, unlike the token-paced §12 lens fixtures) because a
# gate SCENARIO drives steps sequentially and cannot pump input while a settle step waits.
# No frame limit: a slow machine must not outlive the animation. The pane's hangup ends it,
# or its next write if hangups are ignored → no leak. Colours:
# truecolor line + static 256/basic legend (house rule → monochrome regressions fail).

TEXT=${1:-HEARTBEAT}

printf '\033[2J\033[3J\033[H'
stty -echo 2>/dev/null || :

printf '\033[21;3H'
n=16
while [ "$n" -lt 88 ]; do printf '\033[48;5;%dm ' "$n"; n=$((n + 1)); done
printf '\033[0m'
printf '\033[22;3H'
b=0
while [ "$b" -le 7 ]; do printf '\033[4%dm  \033[10%dm  ' "$b" "$b"; b=$((b + 1)); done
printf '\033[0m'

# Each repaint is one synchronized write, so no reader ever sees row 10 erased.
# The first one also draws the title / wait_for sentinel (identical across every
# TEXT): a caller that sees it sees the whole frame.
title='\033[1;1H\033[1;38;2;250;250;250mGATE-REPAINT\033[0m'
while :; do
	printf '\033[?2026h\033[11;1H\033[2K\033[38;2;80;220;120mREPAINT:%s\033[0m%b\033[24;80H\033[?2026l' "$TEXT" "$title" || exit
	title=''
	sleep 0.025
done
