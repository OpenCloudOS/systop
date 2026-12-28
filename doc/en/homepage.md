# Homepage (`home`)

[简体中文](../zh/homepage.md)

Running `systop` without a subcommand opens the homepage. It combines resource summaries with a process/thread list, highlights load with color, and provides direct navigation into submodules. It helps identify leads; it does not automatically declare a root cause.

## Starting

```bash
systop
systop home
systop --interval 2000
systop --interval 2000 home
```

`--interval` is a root option and must precede `home`; `systop home --interval 2000` is invalid. The default interval is 1000 ms.

## Page composition

The upper area contains resource summaries that vary with available data. The lower area contains the process list, and the bottom line contains help or input state. Low-priority fields are omitted on narrow terminals instead of wrapping and breaking the layout.

| Panel | Main content and semantics |
|---|---|
| Header | Hostname, kernel/architecture, uptime, load, and time; kdump state may appear when crashkernel is configured |
| PRC | Process/thread states, running/sleeping/zombie counts, forks, and related counters; no implemented system-wide exit counter |
| CPL | load1/5/15, context switches, interrupts, and CPU count; `csw` / `intr` are deltas for the collection interval |
| CPU | user/system/irq/softirq/idle/iowait/steal/guest and frequency across total CPU capacity; multi-core percentages can exceed 100% |
| MEM | total/available/used, buffer/cache/slab/dirty, and related fields; used is total - available |
| IRQ | Hard-IRQ and major SoftIRQ deltas for the interval |
| NUMA | With multiple nodes: node count, allocation deltas, local-allocation ratio, node memory, and huge pages |
| NET | Interface count, RX/TX byte/packet rates, TCP connections and retransmits, and the busiest interface |
| DSK | Device count, read/write IOPS and throughput, and the busiest device by util |
| PMC | IPC and platform-supported cache/branch/stall metrics through perf_event, or an explicit unavailable state |
| VMM | VM/vCPU counts, aggregate RSS, huge-page VM count, and **aggregate exit rate across all VMs**, not a top-two VM list |
| PSI | `avg10` pressure summaries for CPU, memory, and I/O where the kernel supports them |

Two common interpretation traps:

- `/s` in IRQ and NUMA summaries currently displays the delta between collections without normalizing by elapsed time. It is a per-second rate only with a one-second tick.
- NUMA `local%` is the **allocation-counter ratio** `Δlocal_node / (Δlocal_node + Δother_node)`, not an observed memory-access hit ratio or bandwidth fraction.

The current PMC source is either `perf_event` or unavailable. `/dev/msr` is a legacy label, not a working fallback.

## Process and thread list

The main columns are PID/TID, USER, CPU%, SYSCPU, USRCPU, GUEST, MEM%, RSS, VIRT, state, nice, thread count, last CPU, IO_R/IO_W, and COMMAND.

CPU% uses aggregate `/proc/stat` tick deltas:

```text
per_cpu_delta = Δtotal_cpu_ticks / nrcpu
CPU%          = Δ(utime + stime) / per_cpu_delta × 100
```

Like `top`, `USRCPU` retains guest time already included by the kernel in utime. `GUEST` is a subset and is not added again. Process view aggregates threads by TGID; thread view shows each TID. No delta is fabricated for a first sighting or a changed PID lifetime, and anomalous deltas are checked against system-wide and thread-count limits.

Live homepage sorts the full candidate list rather than retaining only a top 200. `s` cycles sort columns, `S` reverses direction, and `y` / `Y` switches process/thread view. `I` opens command-substring or PID-prefix filtering; Enter applies and Esc cancels the edit. `a` filters by the CPU on which a process last ran.

## Process details

Press Enter on a process or thread to see:

- Identity, CPU/memory/IO, full command line, cgroup, wchan, and scheduling information;
- An expandable `/proc/<pid>/fd` list, with TCP addresses for sockets where available. FDs are read on entry or explicit refresh, not fully scanned every tick;
- Live hotspot functions and callchains using `perf_event_open`. If the target exits, the last samples remain visible and are marked stale.

The profiler binds to the selected PID/TID with `inherit = 0`; it does not automatically cover every child thread. Open individual threads from thread view when needed. Samples include IP, TID, and CALLCHAIN, with a default 999 Hz rate and 128 data pages. If hardware `cycles` cannot be opened or probed as actually running, the profiler falls back to software `cpu-clock`. The `event` field reports only the event that was really opened and is active; it no longer claims unrequested `:ppp` precision.

| Key | Action |
|---|---|
| `Enter` / `→`, `←` | Expand / collapse callchains |
| `f` / `F` | Expand / collapse open files |
| `r` / `R` | Reread fds and maps |
| `s` / `S` | Reset sampling |
| `h` / `H` | Help |
| `Esc` / `Backspace` | Close help or return to the list |
| `q` / `Q` | Quit |

Profiling is constrained by `perf_event_paranoid`, root/capabilities, and `kptr_restrict`. Process details and fds remain available when profiling is not. Mapping and ELF caches do not guarantee coverage of every runtime JIT or newly loaded library.

## Homepage navigation

| Key | Module |
|---|---|
| `c` / `C` | CPU |
| `m` / `M` | Memory |
| `v` / `V` | VMM |
| `i` | IRQ |
| `n` / `N` | Network |
| `d` / `D` | IO |
| `p` / `P` | MSR/PMC |
| `u` / `U` | NUMA |
| `g` / `G` | cgroup |
| `t` / `T` | Topo |
| `l` / `L` | Latency, when built with eBPF |
| `Enter` | Process details |
| `r` / `R` | Redraw only; no forced extra collection |
| `q` / `Q` | Quit |

## Collection implementation

The homepage automatically selects `task_iter` (Linux 5.8+ with availability checks) or procfs. The current selector has no separate taskstats/eBPF backend. Processes are updated on every tick like other collectors. Process I/O data can be reused by the IO collector to avoid duplicate reads.

Implementation lives in `src/top/home/`: collectors aggregate resources, process/process_detail implement process views, process_profiler handles perf sampling, and background/view handle keys and rendering. See the [keyboard reference](keybindings.md) and [module reference](modules.md).
