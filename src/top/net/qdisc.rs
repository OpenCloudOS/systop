// qdisc algorithm and queue statistics via RTM_GETQDISC netlink dumps.
// Only the interface currently shown in the detail view is dumped.

use std::io;

const NLMSG_HDRLEN: usize = 16;
const TCMSG_LEN: usize = 20;
const RTATTR_LEN: usize = 4;
const RTM_NEWQDISC: u16 = 36;
const RTM_GETQDISC: u16 = 38;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const TCA_KIND: u16 = 1;
const TCA_STATS: u16 = 3;
const TCA_STATS2: u16 = 7;
const TCA_STATS_BASIC: u16 = 1;
const TCA_STATS_QUEUE: u16 = 3;
const TCA_STATS_PKT64: u16 = 8;
const TC_H_ROOT: u32 = 0xFFFF_FFFF;
const TC_H_INGRESS: u32 = 0xFFFF_FFF1;

#[inline]
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

#[inline]
fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

#[inline]
fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

#[inline]
fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// One qdisc instance of the selected device. None means the kernel did not
/// export that field (older kernels only provide TCA_STATS, without requeues).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QdiscInfo {
    pub kind: String,
    pub handle: u32,
    pub parent: u32,
    pub bytes: Option<u64>,
    pub packets: Option<u64>,
    pub drops: Option<u32>,
    pub overlimits: Option<u32>,
    pub requeues: Option<u32>,
    pub qlen: Option<u32>,
    pub backlog: Option<u32>,
}

/// Live-only detail data: not part of the recorded .dat payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QdiscSnapshot {
    /// Empty when no detail view is open.
    pub dev: String,
    pub qdiscs: Vec<QdiscInfo>,
    pub error: Option<String>,
}

pub fn handle_str(h: u32) -> String {
    match h {
        TC_H_ROOT => "root".to_string(),
        TC_H_INGRESS => "clsact".to_string(),
        _ => format!("{:x}:{:x}", h >> 16, h & 0xffff),
    }
}

pub fn ifindex_of(dev: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{dev}/ifindex"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

struct Fd(i32);

impl Drop for Fd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// Dump the qdiscs of one device (ifindex 0 dumps every device).
pub fn dump_qdiscs(ifindex: u32) -> io::Result<Vec<QdiscInfo>> {
    let fd = Fd(unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) });
    if fd.0 < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    let bound = unsafe {
        libc::bind(
            fd.0,
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if bound < 0 {
        return Err(io::Error::last_os_error());
    }
    let tv = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            fd.0,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as u32,
        );
    }

    let mut req = [0u8; NLMSG_HDRLEN + TCMSG_LEN];
    req[0..4].copy_from_slice(&((NLMSG_HDRLEN + TCMSG_LEN) as u32).to_ne_bytes());
    req[4..6].copy_from_slice(&RTM_GETQDISC.to_ne_bytes());
    req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes());
    req[20..24].copy_from_slice(&ifindex.to_ne_bytes());
    let sent = unsafe { libc::send(fd.0, req.as_ptr().cast(), req.len(), 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        let n = unsafe { libc::recv(fd.0, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return if out.is_empty() { Err(e) } else { Ok(out) };
        }
        if n == 0 || parse_messages(&buf[..n as usize], ifindex, &mut out) {
            break;
        }
    }
    out.sort_by_key(|q| (q.parent, q.handle));
    Ok(out)
}

/// Parse one recv buffer. Returns true when the dump is complete.
fn parse_messages(data: &[u8], ifindex: u32, out: &mut Vec<QdiscInfo>) -> bool {
    let mut off = 0;
    while off + NLMSG_HDRLEN <= data.len() {
        let len = u32_at(data, off).unwrap_or(0) as usize;
        if len < NLMSG_HDRLEN || off + len > data.len() {
            break;
        }
        let msg = &data[off..off + len];
        let typ = u16_at(msg, 4).unwrap_or(0);
        if typ == NLMSG_DONE || typ == NLMSG_ERROR {
            return true;
        }
        if typ == RTM_NEWQDISC && msg.len() >= NLMSG_HDRLEN + TCMSG_LEN {
            let tc = &msg[NLMSG_HDRLEN..NLMSG_HDRLEN + TCMSG_LEN];
            let idx = u32_at(tc, 4).unwrap_or(0);
            if ifindex == 0 || idx == ifindex {
                let mut q = QdiscInfo {
                    handle: u32_at(tc, 8).unwrap_or(0),
                    parent: u32_at(tc, 12).unwrap_or(0),
                    ..Default::default()
                };
                parse_attrs(&msg[NLMSG_HDRLEN + TCMSG_LEN..], &mut q);
                out.push(q);
            }
        }
        off += align4(len);
    }
    false
}

fn each_attr<'a>(attrs: &'a [u8], mut f: impl FnMut(u16, &'a [u8])) {
    let mut off = 0;
    while off + RTATTR_LEN <= attrs.len() {
        let len = u16_at(attrs, off).unwrap_or(0) as usize;
        let typ = u16_at(attrs, off + 2).unwrap_or(0);
        if len < RTATTR_LEN || off + len > attrs.len() {
            break;
        }
        f(typ, &attrs[off + RTATTR_LEN..off + len]);
        off += align4(len);
    }
}

fn parse_attrs(attrs: &[u8], q: &mut QdiscInfo) {
    let mut stats2 = None;
    let mut stats = None;
    each_attr(attrs, |typ, payload| match typ {
        TCA_KIND => {
            q.kind = String::from_utf8_lossy(payload)
                .trim_end_matches('\0')
                .to_string();
        }
        TCA_STATS2 => stats2 = Some(payload),
        TCA_STATS => stats = Some(payload),
        _ => {}
    });
    if let Some(p) = stats2 {
        parse_stats2(p, q);
    } else if let Some(p) = stats {
        parse_tc_stats(p, q);
    }
}

fn parse_stats2(payload: &[u8], q: &mut QdiscInfo) {
    each_attr(payload, |typ, p| match typ {
        TCA_STATS_BASIC => {
            q.bytes = u64_at(p, 0);
            q.packets = u32_at(p, 8).map(u64::from);
        }
        TCA_STATS_PKT64 => q.packets = u64_at(p, 0),
        TCA_STATS_QUEUE => {
            q.qlen = u32_at(p, 0);
            q.backlog = u32_at(p, 4);
            q.drops = u32_at(p, 8);
            q.requeues = u32_at(p, 12);
            q.overlimits = u32_at(p, 16);
        }
        _ => {}
    });
}

fn parse_tc_stats(p: &[u8], q: &mut QdiscInfo) {
    q.bytes = u64_at(p, 0);
    q.packets = u32_at(p, 8).map(u64::from);
    q.drops = u32_at(p, 12);
    q.overlimits = u32_at(p, 16);
    q.qlen = u32_at(p, 28);
    q.backlog = u32_at(p, 32);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(len: u32, typ: u16) -> Vec<u8> {
        let mut v = vec![0u8; NLMSG_HDRLEN];
        v[0..4].copy_from_slice(&len.to_ne_bytes());
        v[4..6].copy_from_slice(&typ.to_ne_bytes());
        v
    }

    fn attr(typ: u16, payload: &[u8]) -> Vec<u8> {
        let len = RTATTR_LEN + payload.len();
        let mut v = vec![0u8; align4(len)];
        v[0..2].copy_from_slice(&(len as u16).to_ne_bytes());
        v[2..4].copy_from_slice(&typ.to_ne_bytes());
        v[RTATTR_LEN..RTATTR_LEN + payload.len()].copy_from_slice(payload);
        v
    }

    fn nested(typ: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; RTATTR_LEN];
        let len = RTATTR_LEN + payload.len();
        v[0..2].copy_from_slice(&(len as u16).to_ne_bytes());
        v[2..4].copy_from_slice(&typ.to_ne_bytes());
        v.extend_from_slice(payload);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        v
    }

    fn msg(ifindex: u32, handle: u32, parent: u32, attrs: &[u8]) -> Vec<u8> {
        let len = NLMSG_HDRLEN + TCMSG_LEN + attrs.len();
        let mut v = hdr(len as u32, RTM_NEWQDISC);
        let mut tc = vec![0u8; TCMSG_LEN];
        tc[4..8].copy_from_slice(&ifindex.to_ne_bytes());
        tc[8..12].copy_from_slice(&handle.to_ne_bytes());
        tc[12..16].copy_from_slice(&parent.to_ne_bytes());
        v.extend_from_slice(&tc);
        v.extend_from_slice(attrs);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        v
    }

    #[test]
    fn parses_kind_handle_and_stats2() {
        let mut inner = Vec::new();
        let mut basic = 12u64.to_ne_bytes().to_vec();
        basic.extend_from_slice(&7u32.to_ne_bytes());
        inner.extend_from_slice(&nested(TCA_STATS_BASIC, &basic));
        let mut queue = Vec::new();
        for v in [3u32, 400u32, 5u32, 9u32, 2u32] {
            queue.extend_from_slice(&v.to_ne_bytes());
        }
        inner.extend_from_slice(&nested(TCA_STATS_QUEUE, &queue));
        let mut attrs = attr(TCA_KIND, b"fq_codel\0");
        attrs.extend_from_slice(&nested(TCA_STATS2, &inner));
        let data = msg(7, 0, TC_H_ROOT, &attrs);
        let mut out = Vec::new();
        assert!(!parse_messages(&data, 7, &mut out));
        assert_eq!(out.len(), 1);
        let q = &out[0];
        assert_eq!(q.kind, "fq_codel");
        assert_eq!(q.handle, 0);
        assert_eq!(q.parent, TC_H_ROOT);
        assert_eq!(q.bytes, Some(12));
        assert_eq!(q.packets, Some(7));
        assert_eq!(q.qlen, Some(3));
        assert_eq!(q.backlog, Some(400));
        assert_eq!(q.drops, Some(5));
        assert_eq!(q.requeues, Some(9));
        assert_eq!(q.overlimits, Some(2));
    }

    #[test]
    fn filters_by_ifindex_and_stops_at_done() {
        let a = msg(2, 0, TC_H_ROOT, &attr(TCA_KIND, b"mq\0"));
        let b = msg(7, 0, TC_H_ROOT, &attr(TCA_KIND, b"noqueue\0"));
        let mut data = Vec::new();
        data.extend_from_slice(&a);
        data.extend_from_slice(&b);
        data.extend_from_slice(&hdr(NLMSG_HDRLEN as u32, NLMSG_DONE));
        let mut out = Vec::new();
        assert!(parse_messages(&data, 7, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, "noqueue");
    }

    #[test]
    fn falls_back_to_legacy_tc_stats() {
        let mut p = Vec::new();
        p.extend_from_slice(&99u64.to_ne_bytes());
        for v in [8u32, 1u32, 4u32, 0u32, 0u32, 2u32, 30u32] {
            p.extend_from_slice(&v.to_ne_bytes());
        }
        let mut attrs = attr(TCA_KIND, b"pfifo_fast\0");
        attrs.extend_from_slice(&attr(TCA_STATS, &p));
        let mut out = Vec::new();
        parse_messages(&msg(3, 0, TC_H_ROOT, &attrs), 3, &mut out);
        let q = &out[0];
        assert_eq!(q.kind, "pfifo_fast");
        assert_eq!(q.bytes, Some(99));
        assert_eq!(q.packets, Some(8));
        assert_eq!(q.drops, Some(1));
        assert_eq!(q.overlimits, Some(4));
        assert_eq!(q.qlen, Some(2));
        assert_eq!(q.backlog, Some(30));
        assert_eq!(q.requeues, None);
    }

    #[test]
    fn pkt64_overrides_basic_packets() {
        let mut inner = Vec::new();
        let mut basic = 1u64.to_ne_bytes().to_vec();
        basic.extend_from_slice(&2u32.to_ne_bytes());
        inner.extend_from_slice(&nested(TCA_STATS_BASIC, &basic));
        inner.extend_from_slice(&nested(TCA_STATS_PKT64, &5_000_000_000u64.to_ne_bytes()));
        let attrs = nested(TCA_STATS2, &inner);
        let mut out = Vec::new();
        parse_messages(&msg(1, 0, TC_H_ROOT, &attrs), 1, &mut out);
        assert_eq!(out[0].packets, Some(5_000_000_000));
    }

    #[test]
    fn live_dump_reads_qdiscs_of_local_interfaces() {
        let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
            return;
        };
        let mut total = 0;
        let mut kinds = Vec::new();
        for e in entries.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(idx) = ifindex_of(&name) else {
                continue;
            };
            let Ok(qdiscs) = dump_qdiscs(idx) else {
                continue;
            };
            total += qdiscs.len();
            kinds.extend(qdiscs.iter().map(|q| q.kind.clone()));
        }
        assert!(total > 0, "at least one qdisc expected");
        println!("live qdiscs: {total} instance(s), kinds={kinds:?}");
    }

    #[test]
    fn handle_labels() {
        assert_eq!(handle_str(TC_H_ROOT), "root");
        assert_eq!(handle_str(TC_H_INGRESS), "clsact");
        assert_eq!(handle_str(0x0001_0002), "1:2");
    }
}
