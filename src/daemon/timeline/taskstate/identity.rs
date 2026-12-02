use std::{collections::HashMap, fs::File, io::Read, os::unix::fs::FileExt};

use anyhow::{Context, Result, ensure};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Known {
    pub tgid: u32,
    pub source: u32,
    pub generation: u64,
    pub process_generation: u64,
    pub start_ticks: u64,
    pub confirmed_ns: u64,
}
unsafe impl aya::Pod for Known {}

pub(super) struct Pinned {
    pub pid: u32,
    pub ticks: u64,
    stat: File,
}
impl Pinned {
    pub fn open(pid: u32, path: &str) -> Result<Self> {
        let mut stat =
            File::open(path).with_context(|| format!("cannot fix proc object for {pid}"))?;
        let mut text = String::new();
        stat.read_to_string(&mut text)?;
        let ticks = parse_ticks(&text)?;
        Ok(Self { pid, ticks, stat })
    }
    pub fn validate(&self) -> Result<()> {
        let mut bytes = [0; 4096];
        let count = self
            .stat
            .read_at(&mut bytes, 0)
            .with_context(|| format!("proc object for {} exited", self.pid))?;
        let ticks = parse_ticks(std::str::from_utf8(&bytes[..count])?)?;
        ensure!(
            ticks == self.ticks,
            "proc identity changed for {}",
            self.pid
        );
        Ok(())
    }
}

pub(super) fn parse_ticks(text: &str) -> Result<u64> {
    let fields = text.rsplit_once(')').context("invalid proc stat")?.1;
    fields
        .split_whitespace()
        .nth(19)
        .context("missing proc start_ticks")?
        .parse()
        .context("invalid proc start_ticks")
}

pub(super) struct Targets {
    pub processes: HashMap<u32, (Pinned, u64)>,
    pub threads: HashMap<u32, (Pinned, Known)>,
}
impl Targets {
    pub fn open(pids: &[u32], now: u64) -> Result<Self> {
        let mut result = Self {
            processes: HashMap::new(),
            threads: HashMap::new(),
        };
        for (index, &pid) in pids.iter().enumerate() {
            let process = Pinned::open(pid, &format!("/proc/{pid}/stat"))?;
            let process_generation = now
                .checked_add(index as u64)
                .context("identity sequence overflow")?;
            for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
                let entry = entry?;
                let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let Ok(thread) = Pinned::open(tid, &format!("/proc/{pid}/task/{tid}/stat")) else {
                    continue;
                };
                let known = Known {
                    tgid: pid,
                    source: 1,
                    generation: now
                        .checked_add(result.threads.len() as u64 + pids.len() as u64)
                        .context("identity sequence overflow")?,
                    process_generation,
                    start_ticks: thread.ticks,
                    confirmed_ns: now,
                };
                result.threads.insert(tid, (thread, known));
                ensure!(result.threads.len() <= 16_384, "too many target threads");
            }
            process.validate()?;
            result.processes.insert(pid, (process, process_generation));
        }
        Ok(result)
    }
    pub fn confirm(
        &mut self,
        tid: u32,
        kernel: Known,
        now: u64,
        reread: impl FnOnce() -> Result<Known>,
    ) -> Result<Known> {
        let (process, generation) = self
            .processes
            .get(&kernel.tgid)
            .context("not a selected process")?;
        process.validate()?;
        ensure!(
            kernel.generation != 0 && kernel.process_generation == *generation,
            "process generation mismatch"
        );
        if let Some((thread, previous)) = self.threads.get(&tid) {
            if previous.generation == kernel.generation {
                ensure!(
                    previous.tgid == kernel.tgid
                        && previous.process_generation == kernel.process_generation,
                    "thread identity mismatch"
                );
                thread.validate()?;
                return Ok(*previous);
            }
            ensure!(
                thread.validate().is_err(),
                "thread generation changed while fixed proc object is still alive"
            );
        }
        ensure!(
            self.threads.len() < 16_384 || self.threads.contains_key(&tid),
            "thread identity capacity exhausted"
        );
        let thread = Pinned::open(tid, &format!("/proc/{}/task/{tid}/stat", kernel.tgid))?;
        let current = reread()?;
        ensure!(
            current.tgid == kernel.tgid
                && current.generation == kernel.generation
                && current.process_generation == kernel.process_generation,
            "thread changed during proc confirmation"
        );
        process.validate()?;
        thread.validate()?;
        let known = Known {
            start_ticks: thread.ticks,
            confirmed_ns: now,
            ..kernel
        };
        self.threads.insert(tid, (thread, known));
        Ok(known)
    }
    pub fn exited(&mut self, tid: u32, generation: u64) {
        if self
            .threads
            .get(&tid)
            .is_some_and(|(_, known)| known.generation == generation)
        {
            self.threads.remove(&tid);
        }
    }
}

#[cfg(test)]
pub(super) fn process_cpu_and_rss() -> Result<(f64, u64)> {
    let text = std::fs::read_to_string("/proc/self/stat")?;
    let fields: Vec<_> = text
        .rsplit_once(')')
        .context("invalid self stat")?
        .1
        .split_whitespace()
        .collect();
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    ensure!(ticks > 0 && fields.len() > 12, "invalid CPU accounting");
    let cpu = fields[11]
        .parse::<u64>()?
        .saturating_add(fields[12].parse::<u64>()?) as f64
        / ticks as f64;
    let status = std::fs::read_to_string("/proc/self/status")?;
    let rss = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or("0")
        .parse()?;
    Ok((cpu, rss))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticks_remain_ticks_even_with_spaces_in_comm() {
        let text = format!(
            "10 (a ) b) S {}",
            (1..=20)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(parse_ticks(&text).unwrap(), 19);
        assert!(parse_ticks("broken").is_err());
        assert_eq!(std::mem::size_of::<Known>(), 40);
    }
    #[test]
    fn pin_current_process_and_reject_foreign_generation() {
        let pid = std::process::id();
        let mut targets = Targets::open(&[pid], 100).unwrap();
        let known = targets.threads.get(&pid).unwrap().1;
        assert_eq!(
            targets
                .confirm(pid, known, 200, || Ok(known))
                .unwrap()
                .confirmed_ns,
            100
        );
        assert!(
            targets
                .confirm(
                    pid,
                    Known {
                        process_generation: 1,
                        ..known
                    },
                    200,
                    || Ok(known)
                )
                .is_err()
        );
        targets.exited(pid, known.generation + 1);
        assert!(targets.threads.contains_key(&pid));
        targets.exited(pid, known.generation);
        assert!(!targets.threads.contains_key(&pid));
        assert!(
            targets
                .confirm(pid, known, 200, || Ok(Known {
                    generation: known.generation + 1,
                    ..known
                }))
                .is_err()
        );
        assert!(!targets.threads.contains_key(&pid));
        assert_eq!(
            targets
                .confirm(pid, known, 300, || Ok(known))
                .unwrap()
                .confirmed_ns,
            300
        );
    }
}
