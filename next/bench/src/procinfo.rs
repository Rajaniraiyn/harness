//! Outside-in process snapshots for the `agent` group (any child: Rust, Bun, Node):
//! CPU, cycles, context switches, threads, handles, working set, private bytes.
//! Windows: one `NtQuerySystemInformation(SystemProcessInformation)` call.

use std::time::Instant;

/// One snapshot of a process.
#[derive(Debug, Clone)]
pub(crate) struct Snap {
    pub(crate) at: Instant,
    /// User + kernel CPU, all threads (including exited ones), ms.
    pub(crate) cpu_ms: f64,
    /// CPU cycles charged to the process.
    pub(crate) cycles: f64,
    /// (thread id, context switches) of each live thread.
    pub(crate) thread_cs: Vec<(u64, u64)>,
    pub(crate) threads: f64,
    pub(crate) handles: f64,
    /// Working set, KiB.
    pub(crate) ws_kb: f64,
    pub(crate) peak_ws_kb: f64,
    /// Private committed bytes (Task Manager "Commit size" / perfmon "Private Bytes"), KiB.
    pub(crate) private_kb: f64,
    /// Private working set (resident private pages), KiB.
    pub(crate) private_ws_kb: f64,
    pub(crate) commit_kb: f64,
    pub(crate) peak_commit_kb: f64,
}

#[cfg(windows)]
mod imp {
    use std::time::Instant;

    use super::Snap;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
    }

    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = i32::from_ne_bytes(0xC000_0004_u32.to_ne_bytes());
    // x64 `SYSTEM_PROCESS_INFORMATION` / `SYSTEM_THREAD_INFORMATION` offsets.
    const PROC_SIZE: usize = 256;
    const THREAD_SIZE: usize = 80;

    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes"))
    }

    fn u64_at(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(b[o..o + 8].try_into().expect("8 bytes"))
    }

    pub(super) fn snap(pid: u32) -> Option<Snap> {
        thread_local! {
            static BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; 4 << 20]);
        }
        BUF.with_borrow_mut(|buf| {
            loop {
                let mut ret = 0;
                // SAFETY: `buf` is a valid writable buffer of the given length.
                let st = unsafe {
                    NtQuerySystemInformation(
                        SYSTEM_PROCESS_INFORMATION,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &raw mut ret,
                    )
                };
                if st == STATUS_INFO_LENGTH_MISMATCH {
                    let len = (ret as usize).max(buf.len()) * 2;
                    buf.resize(len, 0);
                    continue;
                }
                if st < 0 {
                    return None;
                }
                break;
            }
            let at = Instant::now();
            let mut off = 0;
            loop {
                let p = &buf[off..];
                let next = u32_at(p, 0) as usize;
                let threads = u32_at(p, 4) as usize;
                if u64_at(p, 80) == u64::from(pid) {
                    let thread_cs: Vec<(u64, u64)> = (0..threads)
                        .map(|t| {
                            let th = &p[PROC_SIZE + t * THREAD_SIZE..];
                            (u64_at(th, 48), u64::from(u32_at(th, 64)))
                        })
                        .collect();
                    let kb = |o: usize| u64_at(p, o) as f64 / 1024.0;
                    return Some(Snap {
                        at,
                        cpu_ms: (u64_at(p, 40) + u64_at(p, 48)) as f64 / 1e4,
                        cycles: u64_at(p, 24) as f64,
                        thread_cs,
                        threads: threads as f64,
                        handles: f64::from(u32_at(p, 96)),
                        ws_kb: kb(144),
                        peak_ws_kb: kb(136),
                        private_kb: kb(200),
                        commit_kb: kb(184),
                        peak_commit_kb: kb(192),
                        private_ws_kb: kb(8),
                    });
                }
                if next == 0 {
                    return None;
                }
                off += next;
            }
        })
    }
}

impl Snap {
    /// Context switches from `self` to `later`, per thread: threads that exited in
    /// between are not counted, threads that started count from zero (so never negative).
    pub(crate) fn cswitch_to(&self, later: &Self) -> f64 {
        later
            .thread_cs
            .iter()
            .map(|&(tid, cs)| {
                let before = self
                    .thread_cs
                    .iter()
                    .find(|t| t.0 == tid)
                    .map_or(0, |t| t.1);
                cs.saturating_sub(before)
            })
            .sum::<u64>() as f64
    }
}

/// Snapshot of process `pid` (`None` if gone or unsupported on this OS).
pub(crate) fn snap(pid: u32) -> Option<Snap> {
    #[cfg(windows)]
    return imp::snap(pid);
    #[cfg(target_os = "linux")]
    return linux::snap(pid);
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::time::Instant;

    use super::Snap;

    fn field<T: std::str::FromStr>(status: &str, key: &str) -> Option<T> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    }

    pub(super) fn snap(pid: u32) -> Option<Snap> {
        let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
        let at = Instant::now();
        let status = fs::read_to_string(proc.join("status")).ok()?;
        let stat = fs::read_to_string(proc.join("stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace().skip(11);
        let user = fields.next()?.parse::<f64>().ok()?;
        let kernel = fields.next()?.parse::<f64>().ok()?;
        // SAFETY: this sysconf selector takes no pointer and changes no process state.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 {
            return None;
        }
        let thread_cs = fs::read_dir(proc.join("task"))
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let tid = entry.file_name().to_str()?.parse().ok()?;
                let status = fs::read_to_string(entry.path().join("status")).ok()?;
                let voluntary = field::<u64>(&status, "voluntary_ctxt_switches:")?;
                let involuntary = field::<u64>(&status, "nonvoluntary_ctxt_switches:")?;
                Some((tid, voluntary + involuntary))
            })
            .collect();
        let private = fs::read_to_string(proc.join("smaps_rollup"))
            .ok()
            .and_then(|status| {
                Some(
                    field::<f64>(&status, "Private_Clean:")?
                        + field::<f64>(&status, "Private_Dirty:")?,
                )
            })
            .unwrap_or(f64::NAN);
        Some(Snap {
            at,
            cpu_ms: (user + kernel) * 1000.0 / ticks as f64,
            cycles: f64::NAN,
            thread_cs,
            threads: field(&status, "Threads:")?,
            handles: fs::read_dir(proc.join("fd")).map_or(f64::NAN, |fds| fds.count() as f64),
            ws_kb: field(&status, "VmRSS:").unwrap_or(f64::NAN),
            peak_ws_kb: field(&status, "VmHWM:").unwrap_or(f64::NAN),
            private_kb: private,
            private_ws_kb: private,
            commit_kb: f64::NAN,
            peak_commit_kb: f64::NAN,
        })
    }
}
