# CPU topology (`topo`)

[简体中文](../zh/topo.md)

`systop topo` renders the CPU hardware topology as a tree and, by default, overlays live logical-CPU utilization. It reads sysfs and `/proc/stat`; viewing requires no root privileges.

## Levels and folding

```text
Socket → NUMA → Die → CCX (L3) → Core → Thread (logical CPU)
```

Socket is always retained. Deeper levels appear only when they add information to the current grouping. For example, a level is folded when all `die_id` values are zero or SMT is absent.

| Level | Source | Meaning |
|---|---|---|
| Socket | `cpuN/topology/physical_package_id` | Physical package |
| NUMA | `/sys/devices/system/node/nodeN/cpulist` | NUMA node |
| Die | `cpuN/topology/die_id` | Folded when the platform provides no useful distinction |
| CCX | `cpuN/cache/indexN/shared_cpu_list`, `level == 3` | Derived from the L3 sharing domain |
| Core | `cpuN/topology/core_id` | Physical core |
| Thread | `cpuN/topology/thread_siblings_list` | SMT thread |
| Cluster annotation | `cpuN/topology/cluster_id` | Linux 5.16+; absence only affects the label |

The `cpuN/topology` paths above are under `/sys/devices/system/cpu/`.

## CCX, CCD, and cache ownership

sysfs does not expose authoritative AMD CCX/CCD names, so:

- **CCX means an L3 cache-sharing domain**, not a kernel-provided CCX identity.
- **CCD is approximated by Die**. Whether `die_id` corresponds to a physical CCD is platform-specific; do not treat it as portable proof.
- L1d/L1i/L2 normally attach to the Core matching their sharing domain, and L3 to the CCX. An L3 shared across the whole Socket attaches to the Socket instead.

Cache entries under `cpuN/cache/index*/` provide `level`, `type`, `size`, and `shared_cpu_list`.

## Live utilization and keys

The module reuses the CPU collector's `/proc/stat` delta calculations. Leaves show each logical CPU's `total%`; parent nodes show the average across their CPUs. Live overlay is enabled by default. Static mode skips per-tick CPU sampling.

| Key | Action |
|---|---|
| `t` / `T` | Toggle static topology and live utilization |
| `↑` / `↓` / `k` / `j` | Scroll |
| `PgUp` / `PgDn` / `Home` / `End` | Page or jump to the start/end |
| `h` / `H` | Toggle help |
| `r` / `R` | Redraw without forcing another collection |
| `Esc` / `Backspace` | Return to the homepage |
| `q` / `Q` | Quit standalone mode; return to the homepage when launched from it |

Press `t` / `T` on the homepage to open this module.

## Cost and limits

Static topology is read during initialization. With live overlay enabled, later ticks only update CPU utilization. Missing optional sysfs fields generally remove the corresponding annotation, but failure to read basic CPU topology can abort construction; not every error is guaranteed to degrade gracefully. This module participates in neither daemon recording nor replay.
