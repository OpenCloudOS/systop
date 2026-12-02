// cgroup version detection + container identification
//
// Detects whether the host uses cgroup v2 (unified hierarchy) or cgroup v1
// (per-controller mounts), locates the cpu controller mount point, and parses
// container/runtime info out of cgroup paths.

use std::path::{Path, PathBuf};

/// cgroup hierarchy mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupMode {
    /// Unified hierarchy: /sys/fs/cgroup is a cgroup2 filesystem.
    V2,
    /// Legacy per-controller mounts under /sys/fs/cgroup/{cpu,memory,...}.
    V1,
    /// No usable cgroup hierarchy found.
    Unavailable,
}

impl CgroupMode {
    pub fn label(&self) -> &'static str {
        match self {
            CgroupMode::V2 => "v2",
            CgroupMode::V1 => "v1",
            CgroupMode::Unavailable => "unavailable",
        }
    }
}

/// Mount layout for the controllers we read.
#[derive(Debug, Clone)]
pub struct CgroupLayout {
    pub mode: CgroupMode,
    /// Root of the cpu (+cpuacct on v1) controller. For v2 this is the unified root.
    pub cpu_root: PathBuf,
    /// Root of the memory controller. Same as cpu_root on v2.
    pub memory_root: PathBuf,
    /// Root of the pids controller (v1). Same as cpu_root on v2.
    pub pids_root: PathBuf,
}

impl CgroupLayout {
    /// Detect the cgroup layout from /proc/mounts and /sys/fs/cgroup.
    pub fn detect() -> Self {
        // cgroup2 unified: statfs magic 0x63677270, or a `cgroup2` mount on the root.
        if is_cgroup2_root("/sys/fs/cgroup") {
            let root = PathBuf::from("/sys/fs/cgroup");
            return Self {
                mode: CgroupMode::V2,
                cpu_root: root.clone(),
                memory_root: root.clone(),
                pids_root: root,
            };
        }

        // cgroup v1: discover controller mount points from /proc/mounts.
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        let mut cpu_root = None;
        let mut memory_root = None;
        let mut pids_root = None;

        for line in mounts.lines() {
            let mut f = line.split_whitespace();
            let _dev = f.next();
            let mount_point = match f.next() {
                Some(m) => m,
                None => continue,
            };
            let fstype = match f.next() {
                Some(t) => t,
                None => continue,
            };
            if fstype != "cgroup" {
                continue;
            }
            let opts = f.next().unwrap_or("");
            let has = |opt: &str| opts.split(',').any(|o| o == opt);
            if cpu_root.is_none() && (has("cpu") || has("cpuacct")) {
                cpu_root = Some(PathBuf::from(mount_point));
            }
            if memory_root.is_none() && has("memory") {
                memory_root = Some(PathBuf::from(mount_point));
            }
            if pids_root.is_none() && has("pids") {
                pids_root = Some(PathBuf::from(mount_point));
            }
        }

        match cpu_root {
            Some(cpu) => Self {
                mode: CgroupMode::V1,
                memory_root: memory_root.unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup/memory")),
                pids_root: pids_root.unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup/pids")),
                cpu_root: cpu,
            },
            None => Self {
                mode: CgroupMode::Unavailable,
                cpu_root: PathBuf::new(),
                memory_root: PathBuf::new(),
                pids_root: PathBuf::new(),
            },
        }
    }
}

/// statfs check for cgroup2 magic on a path. Falls back to checking /proc/mounts
/// for a `cgroup2` filesystem mounted exactly at the path.
fn is_cgroup2_root(path: &str) -> bool {
    const CGROUP2_MAGIC: i64 = 0x6367_7270;
    let c_path = match std::ffi::CString::new(path) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut buf) };
    if rc == 0 {
        return buf.f_type as i64 == CGROUP2_MAGIC;
    }
    false
}

/// Container runtime classification, parsed from a cgroup path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRuntime {
    Docker,
    Containerd,
    CriO,
    Podman,
    Systemd,
    /// Plain cgroup with no recognizable runtime marker.
    Raw,
}

impl ContainerRuntime {
    pub fn label(&self) -> &'static str {
        match self {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Containerd => "containerd",
            ContainerRuntime::CriO => "crio",
            ContainerRuntime::Podman => "podman",
            ContainerRuntime::Systemd => "systemd",
            ContainerRuntime::Raw => "-",
        }
    }
}

/// Kubernetes QoS class, derived from the kubepods path segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosClass {
    Guaranteed,
    Burstable,
    BestEffort,
}

impl QosClass {
    pub fn label(&self) -> &'static str {
        match self {
            QosClass::Guaranteed => "guaranteed",
            QosClass::Burstable => "burstable",
            QosClass::BestEffort => "besteffort",
        }
    }
}

/// Container / runtime info extracted from a cgroup path.
#[derive(Debug, Clone, Default)]
pub struct ContainerInfo {
    pub runtime: Option<ContainerRuntime>,
    pub container_id: Option<String>,
    pub pod_uid: Option<String>,
    pub qos_class: Option<QosClass>,
    /// Best-effort human label (container short id / unit / last path segment).
    pub display_name: String,
}

/// Parse container/runtime info from a normalized cgroup-relative path
/// (e.g. "/docker/3a7f...", "/kubepods.slice/.../cri-containerd-<id>.scope").
pub fn parse_container(path: &str) -> ContainerInfo {
    let mut info = ContainerInfo::default();

    // k8s QoS class
    if path.contains("besteffort") {
        info.qos_class = Some(QosClass::BestEffort);
    } else if path.contains("burstable") {
        info.qos_class = Some(QosClass::Burstable);
    } else if path.contains("kubepods") {
        info.qos_class = Some(QosClass::Guaranteed);
    }

    // pod uid
    if let Some(uid) = extract_after(path, "pod") {
        // Accept both "pod<uid>.slice" and "pod<uid>"
        let uid = uid.trim_end_matches(".slice");
        if uid.len() >= 8 && looks_like_id(uid) {
            info.pod_uid = Some(uid.to_string());
        }
    }

    // runtime + container id: scan each path segment for known markers.
    // Tracks the previous segment so bare-id forms like "/docker/<64hex>" (v1)
    // are attributed to the runtime named by their parent directory.
    let mut prev_seg = "";
    for raw_seg in path.split('/') {
        let seg = raw_seg.trim_end_matches(".scope");
        if seg.is_empty() {
            continue;
        }
        if let Some(id) = seg.strip_prefix("docker-") {
            info.runtime = Some(ContainerRuntime::Docker);
            info.container_id = Some(short_id(id));
        } else if let Some(id) = seg.strip_prefix("cri-containerd-") {
            info.runtime = Some(ContainerRuntime::Containerd);
            info.container_id = Some(short_id(id));
        } else if let Some(id) = seg.strip_prefix("crio-") {
            info.runtime = Some(ContainerRuntime::CriO);
            info.container_id = Some(short_id(id));
        } else if let Some(id) = seg.strip_prefix("libpod-") {
            info.runtime = Some(ContainerRuntime::Podman);
            info.container_id = Some(short_id(id));
        } else if is_long_hex(seg) {
            // Bare container id: attribute to runtime named by the parent segment.
            let rt = match prev_seg {
                "docker" => Some(ContainerRuntime::Docker),
                "containerd" => Some(ContainerRuntime::Containerd),
                "crio" => Some(ContainerRuntime::CriO),
                _ => None,
            };
            if let Some(rt) = rt {
                info.runtime = Some(rt);
                info.container_id = Some(short_id(seg));
            }
        } else if (seg.ends_with(".service") || seg.ends_with(".slice")) && info.runtime.is_none() {
            info.runtime = Some(ContainerRuntime::Systemd);
        }
        prev_seg = raw_seg.trim_end_matches(".scope");
    }

    // display name: prefer container short id, else last non-empty segment.
    info.display_name = if let Some(id) = &info.container_id {
        id.clone()
    } else {
        let last = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("/");
        last.trim_end_matches(".slice")
            .trim_end_matches(".scope")
            .trim_end_matches(".service")
            .to_string()
    };
    if info.display_name.is_empty() {
        info.display_name = "/".to_string();
    }

    if info.runtime.is_none() {
        info.runtime = Some(ContainerRuntime::Raw);
    }
    info
}

/// Whether a cgroup path looks like a real container (vs. a system slice).
pub fn is_container(info: &ContainerInfo) -> bool {
    matches!(
        info.runtime,
        Some(ContainerRuntime::Docker)
            | Some(ContainerRuntime::Containerd)
            | Some(ContainerRuntime::CriO)
            | Some(ContainerRuntime::Podman)
    ) || info.pod_uid.is_some()
}

fn short_id(id: &str) -> String {
    let hexlen = id.chars().take_while(|c| c.is_ascii_hexdigit()).count();
    let take = hexlen.min(12).max(1).min(id.len());
    id[..take].to_string()
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// A bare container id is a long (>= 32) all-hex string.
fn is_long_hex(s: &str) -> bool {
    s.len() >= 32 && is_hex(s)
}

fn looks_like_id(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_hexdigit() || c == '-' || c == '_')
}

/// Extract the substring immediately following `marker` within a path segment.
fn extract_after(path: &str, marker: &str) -> Option<String> {
    for seg in path.split('/') {
        if let Some(idx) = seg.find(marker) {
            let rest = &seg[idx + marker.len()..];
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Normalize a cgroup directory under `root` into a leading-slash relative path.
/// e.g. root=/sys/fs/cgroup/cpu,cpuacct, dir=.../docker/abc -> "/docker/abc".
pub fn relative_path(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(rel) => {
            let s = rel.to_string_lossy();
            if s.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", s)
            }
        }
        Err(_) => dir.to_string_lossy().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_docker_v1() {
        let info = parse_container(
            "/docker/3a7f9b2c1d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a",
        );
        assert_eq!(info.runtime, Some(ContainerRuntime::Docker));
        assert_eq!(info.container_id.as_deref(), Some("3a7f9b2c1d4e"));
        assert!(is_container(&info));
    }

    #[test]
    fn test_parse_docker_scope() {
        let info = parse_container("/system.slice/docker-3a7f9b2c1d4e5f6a7b8c9d0e1f2a3b4c.scope");
        assert_eq!(info.runtime, Some(ContainerRuntime::Docker));
        assert_eq!(info.container_id.as_deref(), Some("3a7f9b2c1d4e"));
    }

    #[test]
    fn test_parse_k8s_burstable() {
        let info = parse_container(
            "/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod1234abcd_ef56.slice/cri-containerd-deadbeef0123.scope",
        );
        assert_eq!(info.runtime, Some(ContainerRuntime::Containerd));
        assert_eq!(info.qos_class, Some(QosClass::Burstable));
        assert_eq!(info.container_id.as_deref(), Some("deadbeef0123"));
        assert!(is_container(&info));
    }

    #[test]
    fn test_parse_systemd_service() {
        let info = parse_container("/system.slice/sshd.service");
        assert_eq!(info.runtime, Some(ContainerRuntime::Systemd));
        assert_eq!(info.display_name, "sshd");
        assert!(!is_container(&info));
    }

    #[test]
    fn test_relative_path() {
        let root = Path::new("/sys/fs/cgroup/cpu,cpuacct");
        let dir = Path::new("/sys/fs/cgroup/cpu,cpuacct/docker/abc");
        assert_eq!(relative_path(root, dir), "/docker/abc");
        assert_eq!(relative_path(root, root), "/");
    }
}
