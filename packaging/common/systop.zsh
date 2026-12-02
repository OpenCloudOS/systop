#compdef systop
# zsh completion for systop (static list; regenerate when the CLI changes)

_systop() {
    local -a commands daemon_actions pmu_actions
    commands=(home cpu mem vmm irq net io numa msr topo cgroup lat snapshot daemon pmu timeline bench replay)
    daemon_actions=(start stop status dryrun)
    pmu_actions=(convert ps flame view)

    _arguments -C \
        '(-i --interval)'{-i,--interval}'[Refresh interval in milliseconds]:ms:' \
        '(-h --help)'{-h,--help}'[Show help]' \
        '1:command:->command' \
        '*::arg:->args' && return 0

    case $state in
        command)
            _describe -t commands 'systop command' commands
            ;;
        args)
            case $words[1] in
                daemon) _describe -t actions 'daemon action' daemon_actions ;;
                pmu)    _describe -t actions 'pmu action' pmu_actions ;;
            esac
            ;;
    esac
}

compdef _systop systop
