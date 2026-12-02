# bash completion for systop (static list; regenerate when the CLI changes)
_systop() {
    local cur prev
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local commands="home cpu mem vmm irq net io numa msr topo cgroup lat snapshot daemon pmu timeline bench replay help"
    local daemon_actions="start stop status dryrun"
    local pmu_actions="convert ps flame view"

    case "${COMP_WORDS[1]}" in
        daemon)
            if [[ ${COMP_CWORD} -eq 2 ]]; then
                COMPREPLY=( $(compgen -W "${daemon_actions}" -- "${cur}") )
            else
                COMPREPLY=( $(compgen -W "--config --foreground --clean" -- "${cur}") )
            fi
            return 0
            ;;
        pmu)
            if [[ ${COMP_CWORD} -eq 2 ]]; then
                COMPREPLY=( $(compgen -W "${pmu_actions}" -- "${cur}") )
            else
                COMPREPLY=( $(compgen -W "--input --output --config --from --to --samples --dump --cpus" -- "${cur}") )
            fi
            return 0
            ;;
    esac

    if [[ ${COMP_CWORD} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "${commands}" -- "${cur}") )
    else
        COMPREPLY=( $(compgen -W "-i --interval -h --help" -- "${cur}") )
    fi
    return 0
}
complete -F _systop systop
