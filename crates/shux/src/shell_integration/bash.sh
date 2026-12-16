# shellcheck shell=bash
# shux shell integration for bash: tells shux where each command starts
# (OSC 133;C, with the command's text), how it ended (133;D;<exit>) and where the prompt starts
# (133;A), so `shux pane wait-command` needs no marker of yours.
#
# Add to ~/.bashrc, after ble.sh and starship (a hook added after this one
# would report its own status in place of the command's):
#   eval "$(shux shell-integration bash)"
__shux_osc133_install() {
  [[ $- == *i* ]] || return 0
  # A shell reading its rc has started no command. The flag is an array
  # because bash never exports one: not to a child, not across `exec`, even
  # under allexport, so no other shell's prompt can read it as its own.
  __shux_osc133_ran=()
  # Each hook below is added only if absent, so sourcing twice adds none. No
  # function guard: allexport exports functions, and a child would skip.
  if ((BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4))); then
    printf 'shux shell-integration: bash %s has no PS0; command boundaries need bash 4.4 or newer\n' \
      "$BASH_VERSION" >&2
    return 0
  fi
  # Leaves `$?` as the command left it for the hooks after this one; with
  # errexit on, a non-zero return would end the shell, so it returns 0.
  __shux_osc133_keep() {
    [[ $- == *e* ]] && return 0
    return "$1"
  }
  # The command line percent-encoded into REPLY, at most 1 KiB of it
  # (kitty's `cmdline_url`).
  __shux_osc133_url() {
    local - LC_ALL=C s c h i
    set +x
    s=${1:0:1024}
    REPLY=''
    for ((i = 0; i < ${#s}; i++)); do
      c=${s:i:1}
      case $c in
        [a-zA-Z0-9._~/-]) REPLY+=$c ;;
        *) printf -v h '%%%02X' "'$c" && REPLY+=$h ;;
      esac
    done
  }
  if [[ -n ${BLE_VERSION-} ]]; then
    # ble.sh draws its own marks after a command; report the end before them.
    __shux_osc133_start() {
      local REPLY
      __shux_osc133_url "$1"
      printf '\e]133;C;cmdline_url=%s\a' "$REPLY"
    }
    __shux_osc133_end() {
      local ec=$?
      printf '\e]133;D;%s\a' "$ec"
      __shux_osc133_keep "$ec"
    }
    __shux_osc133_prompt() {
      local ec=$?
      printf '\e]133;A;shux-editor=ble\a'
      __shux_osc133_keep "$ec"
    }
    blehook PREEXEC!=__shux_osc133_start
    blehook POSTEXEC!=__shux_osc133_end
    blehook PRECMD!=__shux_osc133_prompt
    return 0
  fi
  # PS0 is expanded in this shell, not a subshell: the arithmetic marks that
  # this shell started the command, and rides harmlessly as a C parameter.
  # The line PS0 runs for, read back from history. `$1` is its number as
  # PS0's `\!` gives it: the prompt's HISTCMD only when history kept the line,
  # so a line it left out is never named by the one before. With history
  # off the two still match, on the last line it kept.
  __shux_osc133_line() {
    [[ -o history && $1 == "${__shux_osc133_next-}" ]] || return 0
    local h
    h=$(HISTTIMEFORMAT='' builtin history 1)
    [[ $h =~ ^\ *[0-9]+\*?\ \ (.*)$ ]] || return 0
    __shux_osc133_url "${BASH_REMATCH[1]}"
    printf '%s' "$REPLY"
  }
  # shellcheck disable=SC2016  # expanded at each prompt, not now
  [[ ${PS0-} == *'133;C;shux='* ]] ||
    PS0+='\e]133;C;shux=$((__shux_osc133_ran[0] = $$));cmdline_url=$(__shux_osc133_line \!)\a'
  __shux_osc133_precmd() {
    local ec=$?
    __shux_osc133_next=$HISTCMD
    # Only a command this shell started ends here: a new shell's first
    # prompt (`bash`, `sudo -i` typed into this one) must not end its parent's.
    # With promptvars off PS0 cannot mark that, so every prompt reports.
    if [[ ${__shux_osc133_ran[0]-} == "$$" ]] || ! shopt -q promptvars; then
      printf '\e]133;D;%s\a' "$ec"
      __shux_osc133_ran=()
    fi
    # Which line editor reads the prompt: readline, or none (--noediting),
    # which leaves the terminal in line mode even at an idle prompt.
    local editor=none
    [[ -o emacs || -o vi ]] && editor=readline
    printf '\e]133;A;shux-editor=%s\a' "$editor"
    return "$ec"
  }
  [[ ${PROMPT_COMMAND[*]-} == *__shux_osc133_precmd* ]] && return 0
  # First, so it reads the command's status before any other hook runs. It
  # hands that status on; heading an `&&` list, a non-zero one neither runs
  # the ERR trap a second time nor trips errexit.
  # An array runs every element only from bash 5.1; before, only the first.
  if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501)) &&
    [[ $(declare -p PROMPT_COMMAND 2>/dev/null) == "declare -a"* ]]; then
    PROMPT_COMMAND=("__shux_osc133_precmd && :" "${PROMPT_COMMAND[@]}")
  else
    # shellcheck disable=SC2178,SC2128  # this branch runs only when it is not an array
    PROMPT_COMMAND="__shux_osc133_precmd && :${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
  fi
}
__shux_osc133_install
unset -f __shux_osc133_install
