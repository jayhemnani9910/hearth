# bash completion for hearth
_hearth() {
    local cur=${COMP_WORDS[COMP_CWORD]} prev=${COMP_WORDS[COMP_CWORD-1]} cmd= sub= host=() i words
    for ((i = 1; i < COMP_CWORD; i++)); do
        case ${COMP_WORDS[i]} in
            --) COMPREPLY=($(compgen -c -- "$cur")); return ;;
            --host) host=(--host "${COMP_WORDS[++i]}") ;;
            -*) ;;
            *) if [[ -z $cmd ]]; then cmd=${COMP_WORDS[i]}; elif [[ -z $sub ]]; then sub=${COMP_WORDS[i]}; fi ;;
        esac
    done
    # Ids, only from a server that runs already: asking would start one.
    _hearth_ids() {
        [[ -n ${host[*]} || -S ${HEARTH_SOCKET:-${HEARTH_RUNTIME_DIR:-$XDG_RUNTIME_DIR/hearth}/server.sock} ]] || return
        hearth "${host[@]}" --json ls 2>/dev/null </dev/null | grep -oE "\"$1[0-9]+\"" | tr -d '"' | sort -u
    }
    case $prev in
        --host) return ;;
        -c) COMPREPLY=($(compgen -d -- "$cur")); return ;;
        -d) COMPREPLY=($(compgen -W "right down left up" -- "$cur")); return ;;
        -p) COMPREPLY=($(compgen -W "window session right down left up" -- "$cur")); return ;;
        -w) COMPREPLY=($(compgen -W "$(_hearth_ids w)" -- "$cur")); return ;;
        -t | --to)
            case $cmd in tab) words=$(_hearth_ids s) ;; run) words=$(_hearth_ids '[sb]') ;; *) words=$(_hearth_ids b) ;; esac
            COMPREPLY=($(compgen -W "$words" -- "$cur")); return ;;
        --shell) COMPREPLY=($(compgen -W "none login interactive" -- "$cur")); return ;;
        --format) COMPREPLY=($(compgen -W "text html vt" -- "$cur")); return ;;
        --agent) COMPREPLY=($(compgen -W "claude codex all" -- "$cur")); return ;;
    esac
    case $cmd in
        "") words="--host --json --help ls new tab split rename kill close-window close-session focus zoom balance resize swap move move-window select-window run send keys capture wait info status size attach events api action config lua agent server proxy version" ;;
        new) words="-n -c --" ;;
        tab) words="-t -n -c --" ;;
        split) words="-t -d -c --" ;;
        run) words="-p -t --shell -c --close --wait --" ;;
        kill | zoom | info | status) words="-t" ;;
        focus) words="-t -d" ;;
        balance) words="-w" ;;
        resize) words="-t -d --amount" ;;
        send) words="-t --paste" ;;
        keys) words="-t Enter Tab Escape Up Down Left Right C-c C-d" ;;
        capture) words="-t --format --history --join" ;;
        wait) words="-t --timeout --text" ;;
        size) words="-t" ;;
        attach) words="-t --detach" ;;
        swap) words=$(_hearth_ids b) ;;
        move) words="--to -d $(_hearth_ids b)" ;;
        close-window | move-window | select-window) words=$(_hearth_ids w) ;;
        close-session) words=$(_hearth_ids s) ;;
        rename) if [[ -z $sub ]]; then words="session window"; else words=$(_hearth_ids "${sub:0:1}"); fi ;;
        api) [[ -z $sub ]] && words="list describe call" ;;
        action) [[ -z $sub ]] && words="list run" ;;
        config) [[ -z $sub ]] && words="show reload" ;;
        server) if [[ -z $sub ]]; then words="status stop start"; elif [[ $sub == stop ]]; then words="--force"; fi ;;
        agent) if [[ -z $sub ]]; then words="setup remove context status"; else words="--agent --dry-run"; fi ;;
        lua) COMPREPLY=($(compgen -f -- "$cur")); return ;;
    esac
    COMPREPLY=($(compgen -W "$words" -- "$cur"))
}
complete -F _hearth hearth
