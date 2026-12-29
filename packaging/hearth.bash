# bash completion for hearth
_hearth() {
    # bash takes ssh:me@box apart: put it together again.
    local all=() at=0 glue= rest=$COMP_LINE i w
    for ((i = 0; i < ${#COMP_WORDS[@]}; i++)); do
        w=${COMP_WORDS[i]}
        if ((i > 1)) && [[ $rest != [[:space:]]* && ($glue || $w =~ ^[:@]+$) ]]; then all[${#all[@]}-1]+=$w; else all+=("$w"); fi
        rest=${rest#"${rest%%[![:space:]]*}"} rest=${rest#"$w"}
        if [[ $w =~ ^[:@]+$ ]]; then glue=1; else glue=; fi
        ((i == COMP_CWORD)) && at=$((${#all[@]} - 1))
    done
    local COMP_WORDS=("${all[@]}") COMP_CWORD=$at
    local cur=${COMP_WORDS[COMP_CWORD]} prev=${COMP_WORDS[COMP_CWORD-1]} cmd= sub= host=() words
    for ((i = 1; i < COMP_CWORD; i++)); do
        case ${COMP_WORDS[i]} in
            --)
                # A command, then what bash completes for its arguments.
                if ((i + 1 == COMP_CWORD)); then COMPREPLY=($(compgen -c -- "$cur")); else compopt -o default 2>/dev/null; fi
                return ;;
            --host | -H) host=(--host "${COMP_WORDS[++i]}") ;;
            --agent) ((i++)) ;;
            -*) ;;
            *) if [[ -z $cmd ]]; then cmd=${COMP_WORDS[i]}; elif [[ -z $sub ]]; then sub=${COMP_WORDS[i]}; fi ;;
        esac
    done
    # Ids, only from a server that runs already: asking would start one, and
    # ssh would take long or ask for a password.
    _hearth_ids() {
        case ${host[1]} in
            "" | local) [[ -S ${HEARTH_SOCKET:-${HEARTH_RUNTIME_DIR:-$XDG_RUNTIME_DIR/hearth}/server.sock} ]] || return ;;
            ssh:*) return ;;
        esac
        timeout 2 hearth "${host[@]}" --json ls 2>/dev/null </dev/null | sed 's/"restored_from": *"[^"]*"//g' |
            grep -oE "\"$1[0-9]+\"" | tr -d '"' | sort -u
    }
    case $prev in
        --host | -H) return ;;
        -c) compopt -o dirnames 2>/dev/null; return ;;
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
        rename) if [[ -z $sub ]]; then words="session window"; elif [[ $sub == session ]]; then words=$(_hearth_ids s); else words=$(_hearth_ids w); fi ;;
        api) [[ -z $sub ]] && words="list describe call" ;;
        action) [[ -z $sub ]] && words="list run" ;;
        config) [[ -z $sub ]] && words="show reload" ;;
        server) if [[ -z $sub ]]; then words="status stop start"; elif [[ $sub == stop ]]; then words="--force"; fi ;;
        agent)
            case $sub in
                "") words="setup remove context status" ;;
                status) words="idle working blocked done error --app -m" ;;
                setup | remove) words="--agent --dry-run" ;;
            esac ;;
        lua) compopt -o default 2>/dev/null; return ;;
    esac
    COMPREPLY=($(compgen -W "$words" -- "$cur"))
}
complete -F _hearth hearth
