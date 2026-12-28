# Monitoring modules and metrics

[简体中文](../zh/modules.md)

This reference describes current data sources, metric semantics, and primary interactions by module. The tool presents observations rather than automatic root-cause conclusions. CLI and daemon coverage differ; see the [daemon overview](daemon/overview.md).

## USE summaries

`cpu`, `mem`, `io`, and `net` show Utilization → Saturation → Errors. Read them in the order Errors → Saturation → Utilization: check errors or degradation first, then queueing/stalls, and finally busyness.

| Module | Utilization | Saturation | Errors / degradation |
|---|---|---|---|
| CPU | busy, usr/sys, irq/si, iowait, freq | load/cpu, psi-cpu, steal | Cores with anomalous frequency |
| Memory | used, slab, hugetlb | PSI, direct reclaim, swap, compaction failure | OOM, THP failure, and other kernel counters |
| IO | IOPS, throughput, util | aqu-sz, await, inflight, PSI | No reliable error counter in current sources; reports unsupported instead of 0 |
| Network | Rates and link-bandwidth utilization | Retransmits, listen drops, timeouts, orphan, tw, time_squeeze | Interface/protocol errors/drops and backlog drops |

Load, PSI and qdisc detail data are external/live-only signals rather than fields in module `.dat` payloads. Replay shows them as unrecorded instead of zero. Colors highlight values; their thresholds are not universal SLAs.

## CPU (`cpu`)

Sources: `/proc/stat`, cpufreq sysfs, and topology sysfs.

- `user` / `nice` retain guest/guest_nice using `top` semantics. Guest is a subset and is not added twice.
- Guest is not added again to the denominator. `busy = 100% - idle`, so busy includes iowait while iowait remains visible separately.
- Per-CPU percentages, frequency, and Socket/Core/NUMA/online information are available. **No `cstate_residency` field is collected.**
- Heatmaps and tables support large CPU counts. `Tab` / `Shift-Tab` changes the metric, `m` changes the view, and `s` / `S` changes ordering. Arrows move the CPU cursor through the current layout and `PgUp` / `PgDn` jumps by pages; changing metric, ordering, or view keeps the same CPU selected.
- Press `Enter` in the overview to inspect processes that ran on that CPU during the last second, then `Enter` again for the existing process detail page. Membership no longer comes from affinity: a `sched/sched_switch` eBPF program accumulates `TID × CPU` runtime nanoseconds at switch-out. User space reads the selected CPU's cumulative delta every second and adds the unfinished slice of the currently running task.
- `CPU%` is that process's exact runtime share on the selected CPU, where 100% means one logical core is fully busy; TIDs of one process are summed. `RUN/TOTAL` shows TIDs observed in the interval over the process thread count; `PID` / `PPID` / `USER` / `STATE` / `NICE` / `COMMAND` come from procfs. No usr/sys split is provided. Internally the engine still reconciles `TOTAL` (`/proc/stat` `100% - idle`) with `TASKS` (BPF task CPU% sum); `OTHER = TOTAL - TASKS` comes from iowait, steal, jiffy/sample skew, the first baseline, LRU map pressure and IRQ/SOFTIRQ attribution overlap. These details are no longer shown in the header. The header shows same-window user / nice / sys / irq / softirq / iowait / idle percentages in mpstat style; TOTAL/TASKS/OTHER/GAP remain internal for reconciliation and self-tests. Self-tests verify equality without iowait/steal and end-to-end reconciliation when BPF privileges are available.
- The BPF program is loaded and attached only while this list is open, detached on exit, and never recorded. Attaching BPF tracepoints requires privileges. Load/attach failures show an explicit error instead of falling back to an affinity list. Replay explains that the drill-down is live-only.

```bash
systop cpu
systop cpu --per-page 64
```

## Memory (`mem`)

Sources include `/proc/meminfo`, NUMA-node `meminfo`, node `hugepages`, and `/proc/vmstat`.

- Available fields include total/free/available, swap, dirty/writeback, slab, page tables, CMA, HugeTLB, and THP.
- Saturation uses direct reclaim, swap, compaction, PSI, and related signals. OOM/THP failures are cumulative kernel counters.
- Huge pages are shown by node and size.

The current `mem` module has **no separate RSS-sorted process view or Enter process details**. Use the homepage Process list for per-process memory.

## VMM (`vmm`)

For KVM/QEMU hosts. On a host without VMs, VMM reports no VMs without affecting other modules.

| Metric | Current source and meaning |
|---|---|
| VM name / UUID / vCPU count | QEMU `-name` / `-uuid` / `-smp` command-line arguments |
| Virtual memory size | `size` in `/proc/<pid>/statm`; not QEMU `-m` configured memory |
| RSS | Resident field in `statm` |
| THP | Sum of `AnonHugePages` in `smaps_rollup` |
| HugeTLB | `HugetlbPages` in `status` |
| Total QEMU CPU | `/proc` process and thread time deltas |
| vCPU guest / host | Breakdown of thread `gtime` and total time; multiple vCPUs can exceed 100% |
| Other threads | Main loop, iothread, workers, and other non-vCPU threads |
| Exit reasons | `kvm:kvm_exit` eBPF when available, otherwise visible debugfs counters |

There are no `hugepage_2m_count`, `hugepage_1g_count`, or `thp_enabled` recording fields. Exit reasons and rates depend on tracepoints, privileges, and architecture. Do not expect equally detailed reasons from the debugfs fallback.

The list shows VMs, CPU/GUE/HYP/OTHER, memory, and exits. Details expose debugfs files, exit reasons, and threads. `Tab` / Enter opens details, `e` / `E` changes the exit source, and `v` changes the scrolling panel.

## IRQ (`irq`)

Sources are `/proc/interrupts`, `/proc/softirqs`, `/proc/irq/<N>/smp_affinity_list`, and `effective_affinity_list`.

- Shows cumulative per-CPU counts, interval deltas, total deltas, and affinity.
- The list can sort by deltas and other fields, with the cursor following IRQ identity across reorders.
- CPU filtering counts only selected CPUs; its input mode owns text characters.

```bash
systop irq
systop irq --softirq
systop irq --cpu 0-15
```

`Tab` / `Shift-Tab` switches hard/soft IRQ, `c` opens CPU filtering, and `r` is a soft-IRQ alias. See the [homepage](homepage.md) for delta-versus-rate semantics.

## Network (`net`)

Sources include `/proc/net/dev`, `/sys/class/net/<dev>/statistics/`, interface speed/type, `/proc/net/snmp`, `netstat`, `sockstat`, `/proc/net/softnet_stat`, `/proc/softirqs`, `/proc/stat`, `net.core` sysctls, NAPI/RPS sysfs knobs, and an `RTM_GETQDISC` netlink dump.

- Interface bytes, packets, errors, drops, FIFO, collision, and related counters/rates;
- Available TCP/UDP/IP and socket fields including retransmits, listen drops, timeouts, orphan, and tw;
- Physical and virtual interfaces are distinguished by type, and virtual interfaces can be hidden.
- The default Overview shows a `softnet` strip with aggregate proc/drop/squeeze/NET_RX rates and the `[n]` entry hint; `Softnet` shows per-CPU processed/dropped/time_squeeze/RPS-IPI/flow-limit/backlog rates, NET_RX softirq rate, si%, and ksoftirqd / threaded-NAPI CPU%. RPS here is Receive Packet Steering, and `received_rps` counts RPS IPI / backlog wakeups rather than packets. Columns absent from older kernels render as `n/a`; the homepage reads softnet_stat only.
- The interface detail view lists the device's qdisc instances (`TCA_KIND`, parent/handle) with sent bytes/packets, drops, overlimits, requeues, qlen and backlog. It uses `TCA_STATS2` and falls back to the legacy `TCA_STATS` on old kernels (`requeues` shows `n/a` there). Only the device currently in detail is dumped, refreshed every 2s; this data is live-only and is not recorded in `.dat`, so replay shows it as unavailable. `j`/`k` scrolls the qdisc list.
- Diagnosis rules report backlog drops, sustained budget exhaustion, softirq overload, flow limiting, RX imbalance, and saturated ksoftirqd/NAPI threads. No eBPF or trigger rules are involved.

The current collector does **not** expose unified `tx_queue_len`, `tx_timeout`, `vhost_net_*`, or `bridge_fdb_entries` fields. `Tab` cycles interfaces/protocols/softnet, `v` toggles virtual interfaces, `p` opens protocol statistics, and `n` opens the per-CPU softnet view.

## IO (`io`)

Sources are `/proc/diskstats` or block-device sysfs, plus `/proc/<pid>/io`.

| Metric | Meaning |
|---|---|
| `r/s`, `w/s` | I/O-count delta / actual interval |
| Read/write byte rate | Sector delta × 512 / interval |
| Merge rate | Merge-count delta / interval |
| `r_await`, `w_await` | Corresponding I/O-tick delta / I/O-count delta, in ms |
| `aqu-sz` | Weighted queue-time delta / interval |
| `%util` | `io_ticks` delta / interval |
| Process I/O | `rchar/wchar`, syscalls, actual `read_bytes/write_bytes`, and cancelled writes |

There is no `svctm` derived metric. `%util` is not a generic "disk saturation percentage," and multi-queue devices cannot be diagnosed from it alone. `Tab` switches devices/processes, `p` toggles partitions, and `o` opens process I/O.

## MSR / PMC (`msr`)

The name is historical: the module currently uses **`perf_event_open` for hardware performance counters and does not read MSR directly**. Unavailable sources or unopened events show `N/A`, not zero; there is no software `cpu-clock` fallback.

| Metric | Meaning |
|---|---|
| cycles / instructions / IPC | Instruction delta / cycle delta |
| Cache references and misses | Platform-specific x86 and arm64 events; labels must not be interchanged |
| branch / branch miss | Branch and misprediction counters |
| Frontend/backend stall | The platform model determines denominators and whether their sum is valid |
| L1D/DTLB/ITLB/L1I | Independent counters, distinct from LLC |

Rates use actual elapsed wall time. Group reads use `time_enabled/time_running` to handle multiplexing. Online CPUs come from the actual sysfs list rather than max+1. FD count is constrained by `RLIMIT_NOFILE`; exceeding the budget trims CPUs and reports it.

On arm64, generic cache events may map to L1D refill and must not be labelled LLC miss. On some platforms, `ll_cache` / `ll_cache_miss` semantics also cannot form a valid percentage. The ratio then shows `N/A` while absolute event rates remain available. Older recordings lack these semantic markers; rerecord with the current version when possible.

`Tab` / `Shift-Tab` switches overview/per-CPU, and `d` opens per-CPU details. Platform implementations live in `src/top/msr/platform/`.

## NUMA (`numa`)

Shows node memory, huge pages, allocation counters, and per-process page placement. `local%` is not PMU locality, and `/s` is not time-normalized by default. Process scans run every 10 ticks by default and only when needed by the Processes view.

See the [NUMA guide](numa.md) for options, keys, and daemon boundaries.

## PSI (cross-cutting)

Reads `/proc/pressure/{cpu,memory,io}`, requiring Linux 4.20+ with `CONFIG_PSI`. Any resource file that opens can provide that resource; failure to open CPU does not disable all PSI.

- `some`: proportion of time at least one task is stalled on the resource.
- `full`: proportion of time runnable tasks are collectively stalled. The kernel may provide CPU full on Linux 5.13+, but the current external summary/UI does not use it.
- Current module summaries primarily use `avg10`. Other averages or stall deltas in collection structures must not be presented as fully plotted three-window UI curves.

PSI is embedded in the homepage and CPU/Memory/IO summaries, with no standalone subcommand. There is no `[psi]` TOML section, and per-cgroup PSI is not implemented in the cgroup module. Unsupported PSI is marked as such without affecting other modules.

## Topo (`topo`)

Shows Socket → NUMA → Die → CCX(L3) → Core → Thread with cache ownership and live utilization by default. Socket is always retained; only deeper levels that add no grouping information are folded. `t` / `T` toggles static/live mode. See the [Topo guide](topo.md).

## Other modules

- [cgroup](cgroup.md): CPU quota/throttling, memory, cumulative OOM, and PIDs; no daemon recording.
- [Latency](latency.md): eBPF bio/runq histograms; off-CPU and daemon recording are unimplemented.
- [Process recording](daemon/process.md): daemon process backends, reserved fields, and replay.
