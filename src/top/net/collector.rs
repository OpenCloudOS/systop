// Network monitoring - data collector
//
// Parses /proc/net/dev, /proc/net/snmp, /proc/net/netstat,
// /proc/net/sockstat for network statistics.
// Computes delta rates (bytes/s, packets/s) between collection cycles.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::collector::zero_copy::{HeapBufferReader, ZeroCopyReader};

use super::qdisc::{QdiscSnapshot, dump_qdiscs, ifindex_of};
use super::softnet::{SoftnetCollector, SoftnetStats};

/// Maximum sparkline history length
const HISTORY_LEN: usize = 60;
const QDISC_TTL: Duration = Duration::from_secs(2);

// ============================================================================
// Data structures
// ============================================================================

/// Per-interface raw counters from /proc/net/dev
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NetDevCounters {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub rx_fifo: u64,
    pub rx_frame: u64,
    pub rx_compressed: u64,
    pub rx_multicast: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
    pub tx_fifo: u64,
    pub tx_colls: u64,
    pub tx_carrier: u64,
    pub tx_compressed: u64,
}

/// Per-interface computed rates
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NetDevRates {
    pub rx_bytes_per_sec: f64,
    pub rx_packets_per_sec: f64,
    pub tx_bytes_per_sec: f64,
    pub tx_packets_per_sec: f64,
    pub rx_errors_per_sec: f64,
    pub tx_errors_per_sec: f64,
    pub rx_dropped_per_sec: f64,
    pub tx_dropped_per_sec: f64,
}

/// Per-interface full info
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NetInterface {
    pub name: String,
    pub counters: NetDevCounters,
    pub rates: NetDevRates,
    /// Interface type: physical, virtual (tap/veth/bridge), loopback
    pub iface_type: InterfaceType,
    /// Speed in Mbps from /sys/class/net/{dev}/speed (0 if unavailable)
    pub speed_mbps: u64,
    /// Operational state: up/down/unknown
    pub oper_state: String,
    /// RX bytes/s history for sparkline
    pub rx_history: VecDeque<f64>,
    /// TX bytes/s history for sparkline
    pub tx_history: VecDeque<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InterfaceType {
    Physical,
    Loopback,
    Bridge,
    Tap,
    Veth,
    Bond,
    Virtual, // Other virtual types
}

impl InterfaceType {
    pub fn label(&self) -> &str {
        match self {
            InterfaceType::Physical => "phy",
            InterfaceType::Loopback => "lo",
            InterfaceType::Bridge => "br",
            InterfaceType::Tap => "tap",
            InterfaceType::Veth => "veth",
            InterfaceType::Bond => "bond",
            InterfaceType::Virtual => "virt",
        }
    }
}

/// TCP protocol statistics from /proc/net/snmp
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TcpStats {
    pub active_opens: u64,
    pub passive_opens: u64,
    pub attempt_fails: u64,
    pub estab_resets: u64,
    pub curr_estab: u64,
    pub in_segs: u64,
    pub out_segs: u64,
    pub retrans_segs: u64,
    pub in_errs: u64,
    pub out_rsts: u64,
    // Rates (delta)
    pub active_opens_rate: f64,
    pub passive_opens_rate: f64,
    pub retrans_rate: f64,
    pub in_segs_rate: f64,
    pub out_segs_rate: f64,
    pub in_errs_rate: f64,
    pub out_rsts_rate: f64,
}

/// UDP protocol statistics from /proc/net/snmp
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct UdpStats {
    pub in_datagrams: u64,
    pub no_ports: u64,
    pub in_errors: u64,
    pub out_datagrams: u64,
    pub rcvbuf_errors: u64,
    pub sndbuf_errors: u64,
    // Rates
    pub in_rate: f64,
    pub out_rate: f64,
    pub in_errors_rate: f64,
}

/// IP statistics from /proc/net/snmp
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct IpStats {
    pub in_receives: u64,
    pub in_delivers: u64,
    pub out_requests: u64,
    pub forwarding: u64,
    pub in_discards: u64,
    pub out_discards: u64,
    pub in_receives_rate: f64,
    pub out_requests_rate: f64,
}

/// Socket statistics from /proc/net/sockstat
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SockStats {
    pub sockets_used: u64,
    pub tcp_inuse: u64,
    pub tcp_orphan: u64,
    pub tcp_tw: u64,
    pub tcp_alloc: u64,
    pub tcp_mem_pages: u64,
    pub udp_inuse: u64,
    pub udp_mem_pages: u64,
    pub raw_inuse: u64,
    pub frag_inuse: u64,
    pub frag_memory: u64,
}

/// TcpExt stats from /proc/net/netstat (selected fields)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TcpExtStats {
    pub listen_overflows: u64,
    pub listen_drops: u64,
    pub tcp_fast_retrans: u64,
    pub tcp_slow_start_retrans: u64,
    pub tcp_timeouts: u64,
    pub tcp_ofo_queue: u64,
    // Rates
    pub listen_overflows_rate: f64,
    pub listen_drops_rate: f64,
    pub tcp_timeouts_rate: f64,
}

// ============================================================================
// NetCollector
// ============================================================================

/// Network snapshot: interfaces (sorted) + protocol stats + rates.
pub struct NetSnapshot {
    pub interfaces: Vec<NetInterface>,
    pub tcp_stats: TcpStats,
    pub udp_stats: UdpStats,
    pub ip_stats: IpStats,
    pub sock_stats: SockStats,
    pub tcp_ext_stats: TcpExtStats,
    pub total_rx_bytes_per_sec: f64,
    pub total_tx_bytes_per_sec: f64,
    pub total_rx_pkts_per_sec: f64,
    pub total_tx_pkts_per_sec: f64,
    pub softnet: SoftnetStats,
    /// Live-only detail data; not part of the recorded payload.
    pub qdisc: QdiscSnapshot,
}

pub struct NetCollector {
    reader: HeapBufferReader,
    snmp_reader: HeapBufferReader,
    netstat_reader: HeapBufferReader,
    sockstat_reader: HeapBufferReader,
    /// Current interfaces (ordered)
    pub interfaces: Vec<NetInterface>,
    /// Previous raw counters for delta computation
    prev_counters: HashMap<String, NetDevCounters>,
    /// Previous SNMP counters for delta
    prev_tcp_raw: TcpRaw,
    prev_udp_raw: UdpRaw,
    prev_ip_raw: IpRaw,
    prev_tcp_ext_raw: TcpExtRaw,
    /// Protocol stats
    pub tcp_stats: TcpStats,
    pub udp_stats: UdpStats,
    pub ip_stats: IpStats,
    pub sock_stats: SockStats,
    pub tcp_ext_stats: TcpExtStats,
    /// Timestamp of last collection
    last_collect: Instant,
    /// Elapsed seconds since last collection
    elapsed_secs: f64,
    /// Total aggregate rates
    pub total_rx_bytes_per_sec: f64,
    pub total_tx_bytes_per_sec: f64,
    pub total_rx_pkts_per_sec: f64,
    pub total_tx_pkts_per_sec: f64,
    /// True until the first collection has populated the SNMP delta baselines.
    ///
    /// `/proc/net/snmp` and `/proc/net/netstat` expose since-boot cumulative
    /// counters. Their baselines start at 0, so on the very first pass
    /// `delta(cur, 0)` returns the whole cumulative value; dividing that by
    /// the (short) first interval produced absurd rates in the millions/s.
    /// Rate fields are reported as 0 on that first pass instead.
    first_collect: bool,
    softnet: SoftnetCollector,
    qdisc: QdiscSnapshot,
    qdisc_dev: Option<String>,
    qdisc_at: Option<Instant>,
}

/// Raw TCP counters for delta computation
#[derive(Default, Clone)]
struct TcpRaw {
    active_opens: u64,
    passive_opens: u64,
    retrans_segs: u64,
    in_segs: u64,
    out_segs: u64,
    in_errs: u64,
    out_rsts: u64,
}

#[derive(Default, Clone)]
struct UdpRaw {
    in_datagrams: u64,
    out_datagrams: u64,
    in_errors: u64,
}

#[derive(Default, Clone)]
struct IpRaw {
    in_receives: u64,
    out_requests: u64,
}

#[derive(Default, Clone)]
struct TcpExtRaw {
    listen_overflows: u64,
    listen_drops: u64,
    tcp_timeouts: u64,
}

impl Default for NetCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl NetCollector {
    pub fn new() -> Self {
        Self {
            reader: HeapBufferReader::new(16384), // /proc/net/dev can be large with many interfaces
            snmp_reader: HeapBufferReader::new(8192),
            netstat_reader: HeapBufferReader::new(16384),
            sockstat_reader: HeapBufferReader::new(4096),
            interfaces: Vec::new(),
            prev_counters: HashMap::new(),
            prev_tcp_raw: TcpRaw::default(),
            prev_udp_raw: UdpRaw::default(),
            prev_ip_raw: IpRaw::default(),
            prev_tcp_ext_raw: TcpExtRaw::default(),
            tcp_stats: TcpStats::default(),
            udp_stats: UdpStats::default(),
            ip_stats: IpStats::default(),
            sock_stats: SockStats::default(),
            tcp_ext_stats: TcpExtStats::default(),
            last_collect: Instant::now(),
            elapsed_secs: 1.0,
            total_rx_bytes_per_sec: 0.0,
            total_tx_bytes_per_sec: 0.0,
            total_rx_pkts_per_sec: 0.0,
            total_tx_pkts_per_sec: 0.0,
            first_collect: true,
            softnet: SoftnetCollector::new(true),
            qdisc: QdiscSnapshot::default(),
            qdisc_dev: None,
            qdisc_at: None,
        }
    }

    /// Homepage only needs softnet totals; skip per-CPU si%, kthreads and sysfs.
    pub fn with_softnet_detail(mut self, on: bool) -> Self {
        self.softnet.set_detail(on);
        self
    }

    pub fn softnet(&self) -> &SoftnetStats {
        &self.softnet.stats
    }

    pub fn qdisc(&self) -> &QdiscSnapshot {
        &self.qdisc
    }

    /// Only the interface shown in the detail view is dumped.
    pub fn set_qdisc_dev(&mut self, dev: Option<String>) {
        if dev == self.qdisc_dev {
            return;
        }
        self.qdisc_dev = dev;
        self.qdisc = QdiscSnapshot {
            dev: self.qdisc_dev.clone().unwrap_or_default(),
            ..Default::default()
        };
        self.qdisc_at = None;
    }

    fn refresh_qdisc(&mut self, now: Instant) {
        let Some(dev) = &self.qdisc_dev else {
            return;
        };
        if self
            .qdisc_at
            .is_some_and(|t| now.duration_since(t) < QDISC_TTL)
        {
            return;
        }
        self.qdisc_at = Some(now);
        let Some(ifindex) = ifindex_of(dev) else {
            self.qdisc.error = Some("ifindex unavailable".to_string());
            return;
        };
        match dump_qdiscs(ifindex) {
            Ok(qdiscs) => {
                self.qdisc.qdiscs = qdiscs;
                self.qdisc.error = None;
            }
            Err(e) => self.qdisc.error = Some(e.to_string()),
        }
    }

    fn collect_softnet(&mut self) {
        let phys: Vec<&str> = self
            .interfaces
            .iter()
            .filter(|i| i.iface_type == InterfaceType::Physical)
            .map(|i| i.name.as_str())
            .collect();
        self.softnet.collect(self.elapsed_secs, &phys);
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        self.elapsed_secs = now.duration_since(self.last_collect).as_secs_f64();
        if self.elapsed_secs < 0.001 {
            self.elapsed_secs = 1.0;
        }
        self.last_collect = now;

        self.collect_net_dev()?;
        self.collect_snmp();
        self.collect_netstat();
        self.collect_sockstat();
        self.collect_softnet();
        self.refresh_qdisc(now);
        // Baselines are now populated; subsequent passes report real rates.
        self.first_collect = false;

        Ok(())
    }

    /// Cooperative collection: yields CPU between each /proc/net/* file read
    /// to avoid monopolizing CPU in daemon mode.
    pub fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> anyhow::Result<()> {
        let now = Instant::now();
        self.elapsed_secs = now.duration_since(self.last_collect).as_secs_f64();
        if self.elapsed_secs < 0.001 {
            self.elapsed_secs = 1.0;
        }
        self.last_collect = now;

        self.collect_net_dev()?;
        yield_fn();
        self.collect_snmp();
        yield_fn();
        self.collect_netstat();
        yield_fn();
        self.collect_sockstat();
        yield_fn();
        self.collect_softnet();
        self.refresh_qdisc(now);
        // Baselines are now populated; subsequent passes report real rates.
        self.first_collect = false;

        Ok(())
    }

    // ---- /proc/net/dev ----

    fn collect_net_dev(&mut self) -> anyhow::Result<()> {
        let content = self.reader.read_file_str("/proc/net/dev")?;

        let mut new_interfaces: Vec<NetInterface> = Vec::new();
        let mut total_rx: f64 = 0.0;
        let mut total_tx: f64 = 0.0;
        let mut total_rx_pkts: f64 = 0.0;
        let mut total_tx_pkts: f64 = 0.0;

        for line in content.lines().skip(2) {
            // Each line: "  iface: rx_bytes rx_packets ... tx_bytes tx_packets ..."
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (name, rest) = match line.split_once(':') {
                Some((n, r)) => (n.trim(), r.trim()),
                None => continue,
            };

            // Same rationale as `parse_proc_net_table`: never drop a column.
            // Entries are consumed by position (fields[0..16]), so a skipped
            // token would shift every later counter by one. Parse failures
            // become 0 to keep indices stable.
            let fields: Vec<u64> = rest
                .split_whitespace()
                .map(|f| f.parse::<u64>().unwrap_or(0))
                .collect();
            if fields.len() < 16 {
                continue;
            }

            let counters = NetDevCounters {
                rx_bytes: fields[0],
                rx_packets: fields[1],
                rx_errors: fields[2],
                rx_dropped: fields[3],
                rx_fifo: fields[4],
                rx_frame: fields[5],
                rx_compressed: fields[6],
                rx_multicast: fields[7],
                tx_bytes: fields[8],
                tx_packets: fields[9],
                tx_errors: fields[10],
                tx_dropped: fields[11],
                tx_fifo: fields[12],
                tx_colls: fields[13],
                tx_carrier: fields[14],
                tx_compressed: fields[15],
            };

            // Compute rates from previous counters
            let rates = if let Some(prev) = self.prev_counters.get(name) {
                let dt = self.elapsed_secs;
                NetDevRates {
                    rx_bytes_per_sec: delta(counters.rx_bytes, prev.rx_bytes) as f64 / dt,
                    rx_packets_per_sec: delta(counters.rx_packets, prev.rx_packets) as f64 / dt,
                    tx_bytes_per_sec: delta(counters.tx_bytes, prev.tx_bytes) as f64 / dt,
                    tx_packets_per_sec: delta(counters.tx_packets, prev.tx_packets) as f64 / dt,
                    rx_errors_per_sec: delta(counters.rx_errors, prev.rx_errors) as f64 / dt,
                    tx_errors_per_sec: delta(counters.tx_errors, prev.tx_errors) as f64 / dt,
                    rx_dropped_per_sec: delta(counters.rx_dropped, prev.rx_dropped) as f64 / dt,
                    tx_dropped_per_sec: delta(counters.tx_dropped, prev.tx_dropped) as f64 / dt,
                }
            } else {
                NetDevRates::default()
            };

            // Detect interface type
            let iface_type = detect_interface_type(name);

            // Read speed and oper_state from sysfs
            let speed_mbps = read_sysfs_u64(&format!("/sys/class/net/{}/speed", name));
            let oper_state = read_sysfs_string(&format!("/sys/class/net/{}/operstate", name));

            // Look up existing interface to preserve history
            let (mut rx_history, mut tx_history) = self
                .interfaces
                .iter()
                .find(|i| i.name == name)
                .map(|i| (i.rx_history.clone(), i.tx_history.clone()))
                .unwrap_or_else(|| {
                    (
                        VecDeque::with_capacity(HISTORY_LEN),
                        VecDeque::with_capacity(HISTORY_LEN),
                    )
                });

            // Push new history point
            if rx_history.len() >= HISTORY_LEN {
                rx_history.pop_front();
            }
            rx_history.push_back(rates.rx_bytes_per_sec);
            if tx_history.len() >= HISTORY_LEN {
                tx_history.pop_front();
            }
            tx_history.push_back(rates.tx_bytes_per_sec);

            // Accumulate totals (exclude loopback)
            if iface_type != InterfaceType::Loopback {
                total_rx += rates.rx_bytes_per_sec;
                total_tx += rates.tx_bytes_per_sec;
                total_rx_pkts += rates.rx_packets_per_sec;
                total_tx_pkts += rates.tx_packets_per_sec;
            }

            new_interfaces.push(NetInterface {
                name: name.to_string(),
                counters,
                rates,
                iface_type,
                speed_mbps,
                oper_state,
                rx_history,
                tx_history,
            });
        }

        // Store previous counters
        self.prev_counters.clear();
        for iface in &new_interfaces {
            self.prev_counters
                .insert(iface.name.clone(), iface.counters.clone());
        }

        // Sort: physical first, then virtual, then loopback last
        new_interfaces.sort_by(|a, b| {
            let type_order = |t: &InterfaceType| -> u8 {
                match t {
                    InterfaceType::Physical => 0,
                    InterfaceType::Bond => 1,
                    InterfaceType::Bridge => 2,
                    InterfaceType::Tap => 3,
                    InterfaceType::Veth => 4,
                    InterfaceType::Virtual => 5,
                    InterfaceType::Loopback => 6,
                }
            };
            type_order(&a.iface_type)
                .cmp(&type_order(&b.iface_type))
                .then(a.name.cmp(&b.name))
        });

        self.interfaces = new_interfaces;
        self.total_rx_bytes_per_sec = total_rx;
        self.total_tx_bytes_per_sec = total_tx;
        self.total_rx_pkts_per_sec = total_rx_pkts;
        self.total_tx_pkts_per_sec = total_tx_pkts;

        Ok(())
    }

    // ---- /proc/net/snmp ----

    fn collect_snmp(&mut self) {
        let content = match self.snmp_reader.read_file_str("/proc/net/snmp") {
            Ok(c) => c,
            Err(_) => return,
        };

        let parsed = parse_proc_net_table(content);
        let dt = self.elapsed_secs;
        // First pass has no baseline (prev counters are 0), so `delta` would
        // return the kernel's since-boot cumulative value and yield absurd
        // rates. Report 0 until the baselines are established.
        let rate = |cur: u64, prev: u64| -> f64 {
            if self.first_collect {
                0.0
            } else {
                delta(cur, prev) as f64 / dt
            }
        };

        // IP stats
        if let Some(ip) = parsed.get("Ip") {
            let in_receives = get_field(ip, "InReceives");
            let out_requests = get_field(ip, "OutRequests");
            self.ip_stats = IpStats {
                in_receives,
                in_delivers: get_field(ip, "InDelivers"),
                out_requests,
                forwarding: get_field(ip, "Forwarding"),
                in_discards: get_field(ip, "InDiscards"),
                out_discards: get_field(ip, "OutDiscards"),
                in_receives_rate: rate(in_receives, self.prev_ip_raw.in_receives),
                out_requests_rate: rate(out_requests, self.prev_ip_raw.out_requests),
            };
            self.prev_ip_raw = IpRaw {
                in_receives,
                out_requests,
            };
        }

        // TCP stats
        if let Some(tcp) = parsed.get("Tcp") {
            let active_opens = get_field(tcp, "ActiveOpens");
            let passive_opens = get_field(tcp, "PassiveOpens");
            let retrans_segs = get_field(tcp, "RetransSegs");
            let in_segs = get_field(tcp, "InSegs");
            let out_segs = get_field(tcp, "OutSegs");
            let in_errs = get_field(tcp, "InErrs");
            let out_rsts = get_field(tcp, "OutRsts");

            self.tcp_stats = TcpStats {
                active_opens,
                passive_opens,
                attempt_fails: get_field(tcp, "AttemptFails"),
                estab_resets: get_field(tcp, "EstabResets"),
                curr_estab: get_field(tcp, "CurrEstab"),
                in_segs,
                out_segs,
                retrans_segs,
                in_errs,
                out_rsts,
                active_opens_rate: rate(active_opens, self.prev_tcp_raw.active_opens),
                passive_opens_rate: rate(passive_opens, self.prev_tcp_raw.passive_opens),
                retrans_rate: rate(retrans_segs, self.prev_tcp_raw.retrans_segs),
                in_segs_rate: rate(in_segs, self.prev_tcp_raw.in_segs),
                out_segs_rate: rate(out_segs, self.prev_tcp_raw.out_segs),
                in_errs_rate: rate(in_errs, self.prev_tcp_raw.in_errs),
                out_rsts_rate: rate(out_rsts, self.prev_tcp_raw.out_rsts),
            };
            self.prev_tcp_raw = TcpRaw {
                active_opens,
                passive_opens,
                retrans_segs,
                in_segs,
                out_segs,
                in_errs,
                out_rsts,
            };
        }

        // UDP stats
        if let Some(udp) = parsed.get("Udp") {
            let in_datagrams = get_field(udp, "InDatagrams");
            let out_datagrams = get_field(udp, "OutDatagrams");
            let in_errors = get_field(udp, "InErrors");

            self.udp_stats = UdpStats {
                in_datagrams,
                no_ports: get_field(udp, "NoPorts"),
                in_errors,
                out_datagrams,
                rcvbuf_errors: get_field(udp, "RcvbufErrors"),
                sndbuf_errors: get_field(udp, "SndbufErrors"),
                in_rate: rate(in_datagrams, self.prev_udp_raw.in_datagrams),
                out_rate: rate(out_datagrams, self.prev_udp_raw.out_datagrams),
                in_errors_rate: rate(in_errors, self.prev_udp_raw.in_errors),
            };
            self.prev_udp_raw = UdpRaw {
                in_datagrams,
                out_datagrams,
                in_errors,
            };
        }
    }

    // ---- /proc/net/netstat ----

    fn collect_netstat(&mut self) {
        let content = match self.netstat_reader.read_file_str("/proc/net/netstat") {
            Ok(c) => c,
            Err(_) => return,
        };

        let parsed = parse_proc_net_table(content);
        let dt = self.elapsed_secs;
        // Same baseline guard as `collect_snmp`: no previous counters exist on
        // the first pass, so report 0 instead of the cumulative value / dt.
        let rate = |cur: u64, prev: u64| -> f64 {
            if self.first_collect {
                0.0
            } else {
                delta(cur, prev) as f64 / dt
            }
        };

        if let Some(tcp_ext) = parsed.get("TcpExt") {
            let listen_overflows = get_field(tcp_ext, "ListenOverflows");
            let listen_drops = get_field(tcp_ext, "ListenDrops");
            let tcp_timeouts = get_field(tcp_ext, "TCPTimeouts");

            self.tcp_ext_stats = TcpExtStats {
                listen_overflows,
                listen_drops,
                tcp_fast_retrans: get_field(tcp_ext, "TCPFastRetrans"),
                tcp_slow_start_retrans: get_field(tcp_ext, "TCPSlowStartRetrans"),
                tcp_timeouts,
                tcp_ofo_queue: get_field(tcp_ext, "TCPOFOQueue"),
                listen_overflows_rate: rate(
                    listen_overflows,
                    self.prev_tcp_ext_raw.listen_overflows,
                ),
                listen_drops_rate: rate(listen_drops, self.prev_tcp_ext_raw.listen_drops),
                tcp_timeouts_rate: rate(tcp_timeouts, self.prev_tcp_ext_raw.tcp_timeouts),
            };
            self.prev_tcp_ext_raw = TcpExtRaw {
                listen_overflows,
                listen_drops,
                tcp_timeouts,
            };
        }
    }

    // ---- /proc/net/sockstat ----

    fn collect_sockstat(&mut self) {
        let content = match self.sockstat_reader.read_file_str("/proc/net/sockstat") {
            Ok(c) => c,
            Err(_) => return,
        };

        let mut ss = SockStats::default();

        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.is_empty() {
                continue;
            }
            match parts[0] {
                "sockets:" => {
                    // sockets: used 1234
                    ss.sockets_used = get_kv_field(&parts, "used");
                }
                "TCP:" => {
                    ss.tcp_inuse = get_kv_field(&parts, "inuse");
                    ss.tcp_orphan = get_kv_field(&parts, "orphan");
                    ss.tcp_tw = get_kv_field(&parts, "tw");
                    ss.tcp_alloc = get_kv_field(&parts, "alloc");
                    ss.tcp_mem_pages = get_kv_field(&parts, "mem");
                }
                "UDP:" => {
                    ss.udp_inuse = get_kv_field(&parts, "inuse");
                    ss.udp_mem_pages = get_kv_field(&parts, "mem");
                }
                "RAW:" => {
                    ss.raw_inuse = get_kv_field(&parts, "inuse");
                }
                "FRAG:" => {
                    ss.frag_inuse = get_kv_field(&parts, "inuse");
                    ss.frag_memory = get_kv_field(&parts, "memory");
                }
                _ => {}
            }
        }

        self.sock_stats = ss;
    }
}

// ============================================================================
// Utility functions
// ============================================================================

/// Saturating delta
#[inline]
fn delta(cur: u64, prev: u64) -> u64 {
    cur.saturating_sub(prev)
}

/// Detect interface type from name and sysfs
fn detect_interface_type(name: &str) -> InterfaceType {
    if name == "lo" {
        return InterfaceType::Loopback;
    }

    // Check sysfs for type hints
    let _dev_type_path = format!("/sys/class/net/{}/type", name);
    let bridge_path = format!("/sys/class/net/{}/bridge", name);
    let bonding_path = format!("/sys/class/net/{}/bonding", name);
    let tun_flags_path = format!("/sys/class/net/{}/tun_flags", name);

    // Bridge check
    if std::path::Path::new(&bridge_path).exists() {
        return InterfaceType::Bridge;
    }

    // Bond check
    if std::path::Path::new(&bonding_path).exists() {
        return InterfaceType::Bond;
    }

    // TUN/TAP check
    if std::path::Path::new(&tun_flags_path).exists() {
        return InterfaceType::Tap;
    }

    // Name-based heuristics
    if name.starts_with("tap") || name.starts_with("macvtap") {
        return InterfaceType::Tap;
    }
    if name.starts_with("veth") {
        return InterfaceType::Veth;
    }
    if name.starts_with("br") || name.starts_with("virbr") {
        return InterfaceType::Bridge;
    }
    if name.starts_with("bond") {
        return InterfaceType::Bond;
    }
    if name.starts_with("vnet")
        || name.starts_with("docker")
        || name.starts_with("vxlan")
        || name.starts_with("flannel")
        || name.starts_with("cni")
        || name.starts_with("tunl")
    {
        return InterfaceType::Virtual;
    }

    // Check if it's a physical device by looking for /sys/class/net/{name}/device
    let device_path = format!("/sys/class/net/{}/device", name);
    if std::path::Path::new(&device_path).exists() {
        return InterfaceType::Physical;
    }

    // Default: treat as virtual if no PCI device link
    // But common physical names: eth*, en*, ens*, eno*, em*
    if name.starts_with("eth")
        || name.starts_with("en")
        || name.starts_with("em")
        || name.starts_with("ib")
    {
        return InterfaceType::Physical;
    }

    InterfaceType::Virtual
}

/// Read a u64 from a sysfs path, returning 0 on failure.
/// Uses a thread-local ZeroCopyReader to avoid allocation.
fn read_sysfs_u64(path: &str) -> u64 {
    thread_local! {
        static READER: std::cell::RefCell<ZeroCopyReader> = std::cell::RefCell::new(ZeroCopyReader::new());
    }
    READER.with(|r| r.borrow_mut().read_u64(path).unwrap_or(0))
}

/// Read a string from a sysfs path, returning "unknown" on failure.
/// Uses a thread-local ZeroCopyReader to avoid allocation.
fn read_sysfs_string(path: &str) -> String {
    thread_local! {
        static READER: std::cell::RefCell<ZeroCopyReader> = std::cell::RefCell::new(ZeroCopyReader::new());
    }
    READER.with(|r| {
        r.borrow_mut()
            .read_file(path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    })
}

/// Parse /proc/net/snmp and /proc/net/netstat format:
/// Two consecutive lines with same prefix, first = header, second = values
/// Returns: HashMap<prefix, HashMap<field_name, value>>
fn parse_proc_net_table(content: &str) -> HashMap<String, HashMap<String, u64>> {
    let mut result: HashMap<String, HashMap<String, u64>> = HashMap::new();
    let lines: Vec<&str> = content.lines().collect();

    let mut i = 0;
    while i + 1 < lines.len() {
        let header_line = lines[i];
        let value_line = lines[i + 1];

        // Both lines should start with same prefix
        let header_prefix = header_line.split(':').next().unwrap_or("").trim();
        let value_prefix = value_line.split(':').next().unwrap_or("").trim();

        if header_prefix == value_prefix && !header_prefix.is_empty() {
            let headers: Vec<&str> = header_line
                .split_once(':')
                .map(|(_, r)| r)
                .unwrap_or("")
                .split_whitespace()
                .collect();
            // Must NOT drop unparsable values (e.g. Tcp's `MaxConn` is -1,
            // which cannot parse as u64): `headers` keeps every column, so
            // removing an entry here shifts all following values left by one
            // and silently mis-pairs every later field (CurrEstab would end
            // up reporting InSegs). Failures become 0 to keep positions aligned.
            let values: Vec<u64> = value_line
                .split_once(':')
                .map(|(_, r)| r)
                .unwrap_or("")
                .split_whitespace()
                .map(|v| v.parse::<u64>().unwrap_or(0))
                .collect();

            let mut fields = HashMap::new();
            for (h, v) in headers.iter().zip(values.iter()) {
                fields.insert(h.to_string(), *v);
            }
            result.insert(header_prefix.to_string(), fields);
            i += 2;
        } else {
            i += 1;
        }
    }

    result
}

/// Get a field value from parsed SNMP/netstat table
fn get_field(map: &HashMap<String, u64>, key: &str) -> u64 {
    map.get(key).copied().unwrap_or(0)
}

/// Get a key-value field from sockstat format: "TCP: inuse 123 orphan 0 tw 45 ..."
fn get_kv_field(parts: &[&str], key: &str) -> u64 {
    for i in 0..parts.len().saturating_sub(1) {
        if parts[i] == key {
            return parts[i + 1].parse().unwrap_or(0);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_table_pairs_header_with_values() {
        let content = "Ip: Forwarding DefaultTTL InReceives OutRequests\n\
                       Ip: 1 64 1000 800\n\
                       Tcp: ActiveOpens PassiveOpens InSegs\n\
                       Tcp: 5 10 2000\n";
        let parsed = parse_proc_net_table(content);
        let ip = parsed.get("Ip").expect("Ip section");
        assert_eq!(get_field(ip, "InReceives"), 1000);
        assert_eq!(get_field(ip, "OutRequests"), 800);
        let tcp = parsed.get("Tcp").expect("Tcp section");
        assert_eq!(get_field(tcp, "ActiveOpens"), 5);
        assert_eq!(get_field(tcp, "InSegs"), 2000);
        // Missing field defaults to 0.
        assert_eq!(get_field(tcp, "RetransSegs"), 0);
    }

    #[test]
    fn net_table_skips_unpaired_lines() {
        // A lone header with no matching value line must not produce a section.
        let content = "IpExt: InNoRoutes\nUnrelated noise\n";
        let parsed = parse_proc_net_table(content);
        assert!(parsed.get("IpExt").is_none());
    }

    #[test]
    fn sockstat_kv_field_lookup() {
        let line = "TCP: inuse 10 orphan 0 tw 5 alloc 12 mem 3";
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(get_kv_field(&parts, "inuse"), 10);
        assert_eq!(get_kv_field(&parts, "tw"), 5);
        assert_eq!(get_kv_field(&parts, "mem"), 3);
        assert_eq!(get_kv_field(&parts, "absent"), 0);
    }

    #[test]
    fn interface_type_from_name_heuristics() {
        // These resolve via name heuristics independent of a real sysfs entry.
        assert_eq!(detect_interface_type("lo"), InterfaceType::Loopback);
        assert_eq!(detect_interface_type("tap0"), InterfaceType::Tap);
        assert_eq!(detect_interface_type("veth1234"), InterfaceType::Veth);
        assert_eq!(detect_interface_type("bond0"), InterfaceType::Bond);
        assert_eq!(detect_interface_type("vnet0"), InterfaceType::Virtual);
    }
}
