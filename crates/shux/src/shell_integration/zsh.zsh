# shux shell integration for zsh: tells shux where each command starts
# (OSC 133;C, with the command's text), how it ended (133;D;<exit>) and where the prompt starts
# (133;A), so `shux pane wait-command` needs no marker of yours.
#
# Add to ~/.zshrc, after any prompt framework:
#   eval "$(shux shell-integration zsh)"
__shux_osc133_install() {
  [[ -o interactive ]] || return 0
  # A shell reading its rc has started no command. Inherited (allexport
  # exports it), the flag would make its first prompt end its parent's.
  typeset -g __shux_osc133_ran=
  (( ${+functions[__shux_osc133_precmd]} )) && return 0
  # The command line, percent-encoded byte by byte, at most 1 KiB of it
  # (kitty's `cmdline_url`).
  __shux_osc133_preexec() {
    typeset -g __shux_osc133_ran=1
    emulate -L zsh
    setopt no_multibyte no_xtrace
    local LC_ALL=C s=${1[1,1024]} url= c h
    for c in ${(s::)s}; do
      case $c in
        [a-zA-Z0-9._~/-]) url+=$c ;;
        *) printf -v h '%%%02X' "'$c" && url+=$h ;;
      esac
    done
    print -rn -- $'\e]133;C;cmdline_url='"$url"$'\a'
  }
  __shux_osc133_precmd() {
    local ec=$?
    # Only a command this shell started ends here: a new shell's first
    # prompt (`zsh`, `sudo -i` typed into this one) must not end its parent's.
    if [[ -n ${__shux_osc133_ran-} ]]; then
      print -n "\e]133;D;${ec}\a"
      __shux_osc133_ran=
    fi
    print -n '\e]133;A;shux-editor=zsh\a'
    # zsh gives every hook, and the prompt, the command's own status, so a
    # non-zero return would only run ZERR again or trip ERR_EXIT.
    return 0
  }
  # Declared first: under NO_UNSET an unset array cannot be read.
  typeset -ga preexec_functions precmd_functions
  # First, so they run before any other hook touches the status.
  preexec_functions=(__shux_osc133_preexec $preexec_functions)
  precmd_functions=(__shux_osc133_precmd $precmd_functions)
}
__shux_osc133_install
unset -f __shux_osc133_install
