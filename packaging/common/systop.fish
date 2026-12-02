# fish completion for systop (static list; regenerate when the CLI changes)
set -l commands home cpu mem vmm irq net io numa msr topo cgroup lat snapshot daemon pmu timeline bench replay

complete -c systop -f
complete -c systop -n "not __fish_seen_subcommand_from $commands" -a "$commands"
complete -c systop -n '__fish_seen_subcommand_from daemon' -a 'start stop status dryrun'
complete -c systop -n '__fish_seen_subcommand_from pmu' -a 'convert ps flame view'
complete -c systop -s i -l interval -r -d 'Refresh interval in milliseconds'
complete -c systop -s h -l help -d 'Show help'
complete -c systop -l config -r -d 'Path to daemon.toml'
complete -c systop -n '__fish_seen_subcommand_from daemon pmu' -l from -r -d 'Window start'
complete -c systop -n '__fish_seen_subcommand_from daemon pmu' -l to -r -d 'Window end'
