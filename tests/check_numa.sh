#!/bin/bash
#
# check_numa.sh — Detect cross-NUMA memory allocation for a running systop process.
#
# Usage:
#   ./check_numa.sh                  # auto-detect systop PID
#   ./check_numa.sh -p <PID>         # specify PID manually
#   ./check_numa.sh -t <THRESHOLD>   # set cross-NUMA warning threshold (default: 20%)
#
# Exit codes:
#   0 — PASS: no cross-NUMA issues detected
#   1 — ERROR: systop process not found or invalid arguments
#   2 — WARN: cross-NUMA memory allocation or CPU affinity issues detected

set -euo pipefail

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
PID=""
THRESHOLD=5  # percentage threshold for cross-NUMA warning
PROCESS_NAME="systop"

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------
usage() {
    printf "Usage: %s [-p PID] [-t THRESHOLD] [-h]\n" "$(basename "$0")"
    printf "\n"
    printf "Options:\n"
    printf "  -p PID        Specify the systop process PID\n"
    printf "  -t THRESHOLD  Cross-NUMA warning threshold in %% (default: %d)\n" "$THRESHOLD"
    printf "  -h            Show this help message\n"
    exit 1
}

while getopts "p:t:h" opt; do
    case "$opt" in
        p) PID="$OPTARG" ;;
        t) THRESHOLD="$OPTARG" ;;
        h) usage ;;
        *) usage ;;
    esac
done

# ---------------------------------------------------------------------------
# Find systop process
# ---------------------------------------------------------------------------
if [ -z "$PID" ]; then
    PID=$(pgrep -x "$PROCESS_NAME" 2>/dev/null | head -1) || true
    if [ -z "$PID" ]; then
        printf "ERROR: No running '%s' process found.\n" "$PROCESS_NAME"
        printf "Use -p <PID> to specify a process ID manually.\n"
        exit 1
    fi
fi

if [ ! -d "/proc/$PID" ]; then
    printf "ERROR: Process with PID %s does not exist.\n" "$PID"
    exit 1
fi

PROC_COMM=$(cat "/proc/$PID/comm" 2>/dev/null || echo "unknown")
printf "Checking NUMA status for PID %s (%s)\n" "$PID" "$PROC_COMM"
printf "Cross-NUMA threshold: %s%%\n\n" "$THRESHOLD"

WARN=0

# ---------------------------------------------------------------------------
# Part 1: Parse /proc/{pid}/numa_maps for memory distribution
# ---------------------------------------------------------------------------
NUMA_MAPS="/proc/$PID/numa_maps"
if [ ! -r "$NUMA_MAPS" ]; then
    printf "ERROR: Cannot read %s (permission denied or process exited).\n" "$NUMA_MAPS"
    exit 1
fi

printf "=== NUMA Memory Distribution ===\n\n"

# Parse N<id>=<pages> fields from numa_maps, sum pages per node.
# Output: "node_id total_pages" per line, sorted by node_id.
NODE_PAGES=$(awk '
{
    for (i = 1; i <= NF; i++) {
        if ($i ~ /^N[0-9]+=/) {
            split($i, a, "=")
            node = substr(a[1], 2)  # strip leading "N"
            pages = a[2] + 0
            nodes[node] += pages
        }
    }
}
END {
    for (n in nodes) {
        print n, nodes[n]
    }
}
' "$NUMA_MAPS" | sort -n -k1)

if [ -z "$NODE_PAGES" ]; then
    printf "  (no NUMA page data found in numa_maps)\n\n"
else
    # Calculate total pages
    TOTAL_PAGES=$(printf "%s\n" "$NODE_PAGES" | awk '{sum += $2} END {print sum}')
    TOTAL_KB=$((TOTAL_PAGES * 4))

    printf "  %-10s %12s %12s %8s\n" "Node" "Pages" "KB" "Pct"
    printf "  %-10s %12s %12s %8s\n" "----" "-----" "--" "---"

    # Track nodes with memory and find the dominant node
    MAX_PAGES=0
    MAX_NODE=""

    while read -r NODE PAGES; do
        KB=$((PAGES * 4))
        if [ "$TOTAL_PAGES" -gt 0 ]; then
            PCT=$(awk "BEGIN {printf \"%.1f\", ($PAGES / $TOTAL_PAGES) * 100}")
        else
            PCT="0.0"
        fi
        printf "  %-10s %12s %12s %7s%%\n" "Node $NODE" "$PAGES" "$KB" "$PCT"

        if [ "$PAGES" -gt "$MAX_PAGES" ]; then
            MAX_PAGES=$PAGES
            MAX_NODE=$NODE
        fi
    done <<< "$NODE_PAGES"

    printf "  %-10s %12s %12s %8s\n" "Total" "$TOTAL_PAGES" "$TOTAL_KB" "100.0%"
    printf "\n"

    # Check if any non-dominant node exceeds the threshold
    NUM_NODES=$(printf "%s\n" "$NODE_PAGES" | wc -l)
    if [ "$NUM_NODES" -gt 1 ]; then
        while read -r NODE PAGES; do
            if [ "$NODE" != "$MAX_NODE" ] && [ "$TOTAL_PAGES" -gt 0 ]; then
                PCT_VAL=$(awk "BEGIN {printf \"%.1f\", ($PAGES / $TOTAL_PAGES) * 100}")
                EXCEEDS=$(awk "BEGIN {print ($PCT_VAL > $THRESHOLD) ? 1 : 0}" PCT_VAL="$PCT_VAL" THRESHOLD="$THRESHOLD")
                if [ "$EXCEEDS" -eq 1 ]; then
                    printf "  WARN: Node %s has %s%% of memory (threshold: %s%%)\n" "$NODE" "$PCT_VAL" "$THRESHOLD"
                    WARN=1
                fi
            fi
        done <<< "$NODE_PAGES"
    fi
    printf "\n"
fi

# ---------------------------------------------------------------------------
# Part 2: Check thread CPU affinity
# ---------------------------------------------------------------------------
printf "=== Thread CPU Affinity ===\n\n"

# Build a map of CPU → NUMA node from sysfs
declare -A CPU_TO_NODE
for NODE_DIR in /sys/devices/system/node/node[0-9]*; do
    [ -d "$NODE_DIR" ] || continue
    NODE_ID=$(basename "$NODE_DIR" | sed 's/node//')
    CPULIST_FILE="$NODE_DIR/cpulist"
    [ -r "$CPULIST_FILE" ] || continue

    # Expand cpulist (e.g., "0-3,8-11") into individual CPU IDs
    CPULIST=$(cat "$CPULIST_FILE")
    # Parse comma-separated ranges
    IFS=',' read -ra RANGES <<< "$CPULIST"
    for RANGE in "${RANGES[@]}"; do
        if [[ "$RANGE" == *-* ]]; then
            START=${RANGE%-*}
            END=${RANGE#*-}
            for ((CPU=START; CPU<=END; CPU++)); do
                CPU_TO_NODE[$CPU]=$NODE_ID
            done
        else
            CPU_TO_NODE[$RANGE]=$NODE_ID
        fi
    done
done

TASK_DIR="/proc/$PID/task"
if [ ! -d "$TASK_DIR" ]; then
    printf "  ERROR: Cannot read %s\n" "$TASK_DIR"
    exit 1
fi

printf "  %-8s %-20s %-20s %-10s\n" "TID" "Name" "Cpus_allowed" "NUMA Node(s)"
printf "  %-8s %-20s %-20s %-10s\n" "---" "----" "------------" "------------"

AFFINITY_WARN=0

for TASK in "$TASK_DIR"/[0-9]*; do
    TID=$(basename "$TASK")
    STATUS_FILE="$TASK/status"
    [ -r "$STATUS_FILE" ] || continue

    TNAME=$(awk '/^Name:/ {print $2}' "$STATUS_FILE" 2>/dev/null || echo "?")
    CPUS_ALLOWED=$(awk '/^Cpus_allowed:/ {print $2}' "$STATUS_FILE" 2>/dev/null || echo "?")
    CPUS_ALLOWED_LIST=$(awk '/^Cpus_allowed_list:/ {print $2}' "$STATUS_FILE" 2>/dev/null || echo "?")

    # Determine which NUMA nodes this thread can run on
    THREAD_NODES=""
    if [ "$CPUS_ALLOWED_LIST" != "?" ]; then
        # Parse the CPU list and map to NUMA nodes
        declare -A SEEN_NODES
        IFS=',' read -ra RANGES <<< "$CPUS_ALLOWED_LIST"
        for RANGE in "${RANGES[@]}"; do
            if [[ "$RANGE" == *-* ]]; then
                START=${RANGE%-*}
                END=${RANGE#*-}
                for ((CPU=START; CPU<=END; CPU++)); do
                    N=${CPU_TO_NODE[$CPU]:-"?"}
                    SEEN_NODES[$N]=1
                done
            else
                N=${CPU_TO_NODE[$RANGE]:-"?"}
                SEEN_NODES[$N]=1
            fi
        done
        THREAD_NODES=$(printf "%s\n" "${!SEEN_NODES[@]}" | sort -n | tr '\n' ',' | sed 's/,$//')
        unset SEEN_NODES
    fi

    printf "  %-8s %-20s %-20s %-10s\n" "$TID" "$TNAME" "$CPUS_ALLOWED_LIST" "$THREAD_NODES"

    # Warn if a thread spans multiple NUMA nodes
    NODE_COUNT=$(printf "%s" "$THREAD_NODES" | tr ',' '\n' | wc -l)
    if [ "$NODE_COUNT" -gt 1 ]; then
        printf "    ^ WARN: thread %s (%s) spans NUMA nodes: %s\n" "$TID" "$TNAME" "$THREAD_NODES"
        AFFINITY_WARN=1
    fi
done

printf "\n"

if [ "$AFFINITY_WARN" -eq 1 ]; then
    printf "  WARN: Some threads have CPU affinity spanning multiple NUMA nodes.\n\n"
    WARN=1
fi

# ---------------------------------------------------------------------------
# Final verdict
# ---------------------------------------------------------------------------
if [ "$WARN" -eq 1 ]; then
    printf "Result: WARN — cross-NUMA issues detected (see warnings above)\n"
    exit 2
else
    printf "Result: PASS — no cross-NUMA issues detected\n"
    exit 0
fi
