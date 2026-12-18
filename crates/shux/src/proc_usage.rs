//! CPU and resident memory of a pane's processes, read from the kernel.
//! CPU is the share of one core used since the previous read of a process.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// One process's total CPU time and resident memory, now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Usage {
    cpu_ns: u64,
    rss: u64,
}

/// What a set of processes uses: `cpu_pct` is `None` until one of them has
/// been read before, or started since the previous read.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Load {
    pub cpu_pct: Option<f64>,
    pub rss_bytes: u64,
}

/// Previous readings, kept between overview calls.
#[derive(Debug, Default)]
pub(crate) struct Sampler {
    /// By pid and start time, so a reused pid starts afresh.
    last: HashMap<(i32, u64), (u64, Instant)>,
    /// When the previous read was, and the process start clock then.
    prev: Option<(Instant, Option<u64>)>,
}

impl Sampler {
    /// Reads the members of each process group in `groups`, per entry; a
    /// process seen in two entries counts in both.
    pub(crate) fn sample(&mut self, groups: &[Vec<i32>]) -> Vec<Load> {
        let members = Members::read();
        let now = Instant::now();
        let clock = crate::procinfo::start_clock();
        let prev = self.prev.replace((now, clock));
        let mut seen = HashSet::new();
        let loads = groups
            .iter()
            .map(|pgids| {
                let mut pids: Vec<i32> = pgids.iter().flat_map(|g| members.of(*g)).collect();
                pids.sort_unstable();
                pids.dedup();
                let mut load = Load::default();
                // Each process's share of a core over its own time in the
                // window, summed. One unseen before counts all its CPU time,
                // over the part of the window it lived, only if it started
                // since the last read (a job brought to the front did not);
                // otherwise this read is its baseline.
                let mut pct: Option<f64> = None;
                for pid in pids {
                    let Some(u) = usage(pid) else { continue };
                    let start = crate::procinfo::info(pid as u32).map(|i| i.start);
                    let key = (pid, start.unwrap_or(0));
                    seen.insert(key);
                    load.rss_bytes += u.rss;
                    let from = match (self.last.get(&key), prev, start, clock) {
                        (Some(&(ns, at)), ..) => Some((ns, now.duration_since(at))),
                        (None, Some((at, Some(was))), Some(s), Some(is))
                            if s >= was && is > was =>
                        {
                            let lived = is.saturating_sub(s) as f64 / (is - was) as f64;
                            Some((0, now.duration_since(at).mul_f64(lived.min(1.0))))
                        }
                        _ => None,
                    };
                    if let Some((ns, wall)) = from {
                        let wall = wall.as_nanos() as f64;
                        let share = if wall > 0.0 {
                            u.cpu_ns.saturating_sub(ns) as f64 * 100.0 / wall
                        } else {
                            0.0
                        };
                        pct = Some(pct.unwrap_or(0.0) + share);
                    }
                    self.last.insert(key, (u.cpu_ns, now));
                }
                load.cpu_pct = pct;
                load
            })
            .collect();
        self.last.retain(|key, _| seen.contains(key));
        loads
    }
}

/// Which processes are in which group.
pub(crate) struct Members {
    #[cfg(target_os = "linux")]
    by_group: HashMap<i32, Vec<i32>>,
}

impl Members {
    #[cfg(target_os = "linux")]
    pub(crate) fn read() -> Self {
        let mut by_group: HashMap<i32, Vec<i32>> = HashMap::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for entry in dir.flatten() {
                let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                    continue;
                };
                if let Some(stat) = linux::stat(pid) {
                    by_group.entry(stat.pgrp).or_default().push(pid);
                }
            }
        }
        Self { by_group }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn of(&self, group: i32) -> Vec<i32> {
        self.by_group.get(&group).cloned().unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn read() -> Self {
        Self {}
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn of(&self, group: i32) -> Vec<i32> {
        macos::group(group)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn read() -> Self {
        Self {}
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn of(&self, _group: i32) -> Vec<i32> {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
fn usage(pid: i32) -> Option<Usage> {
    macos::usage(pid)
}

#[cfg(target_os = "linux")]
fn usage(pid: i32) -> Option<Usage> {
    let stat = linux::stat(pid)?;
    Some(Usage {
        cpu_ns: stat.cpu_ns,
        rss: stat.rss,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn usage(_pid: i32) -> Option<Usage> {
    None
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Usage;

    /// The members of process group `group`.
    /// `libproc.h`; libc does not name it.
    const PROC_PGRP_ONLY: u32 = 2;

    pub(super) fn group(group: i32) -> Vec<i32> {
        let mut pids = vec![0i32; 64];
        loop {
            let bytes = i32::try_from(pids.len() * std::mem::size_of::<i32>()).unwrap_or(i32::MAX);
            // SAFETY: the buffer is `bytes` long and lives across the call,
            // which only writes into it.
            let got = unsafe {
                libc::proc_listpids(
                    PROC_PGRP_ONLY,
                    group as u32,
                    pids.as_mut_ptr().cast(),
                    bytes,
                )
            };
            if got <= 0 {
                return Vec::new();
            }
            // A full buffer may have been cut short: ask again, larger.
            if got >= bytes && pids.len() < 65_536 {
                pids.resize(pids.len() * 4, 0);
                continue;
            }
            pids.truncate(got as usize / std::mem::size_of::<i32>());
            pids.retain(|&p| p > 0);
            return pids;
        }
    }

    pub(super) fn usage(pid: i32) -> Option<Usage> {
        // SAFETY: proc_taskinfo is plain old data; all zeroes is valid.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
        // SAFETY: `info` is `size` bytes and outlives the call.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        if got != size {
            return None;
        }
        let ticks = info.pti_total_user.saturating_add(info.pti_total_system);
        Some(Usage {
            cpu_ns: to_ns(ticks),
            rss: info.pti_resident_size,
        })
    }

    /// Task times are Mach absolute-time units, which are not nanoseconds on
    /// Apple silicon.
    #[expect(
        deprecated,
        reason = "libc's own binding; mach2 would be a new dependency for one call"
    )]
    fn to_ns(ticks: u64) -> u64 {
        static BASE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
        let (numer, denom) = *BASE.get_or_init(|| {
            let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
            // SAFETY: writes the two fields of `base`, which outlives the call.
            let ok = unsafe { libc::mach_timebase_info(&mut base) } == 0;
            if ok && base.denom != 0 {
                (base.numer, base.denom)
            } else {
                (1, 1)
            }
        });
        (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
    }
}

#[cfg(target_os = "linux")]
mod linux {
    pub(super) struct Stat {
        pub pgrp: i32,
        pub cpu_ns: u64,
        pub rss: u64,
    }

    /// `/proc/<pid>/stat`, read past the command name, which may hold spaces
    /// and parentheses.
    pub(super) fn stat(pid: i32) -> Option<Stat> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &raw[raw.rfind(')')? + 2..];
        let f: Vec<&str> = rest.split(' ').collect();
        // Fields from 3 (state): pgrp is 5, utime 14, stime 15, rss 24.
        let at = |n: usize| f.get(n - 3).and_then(|s| s.parse::<u64>().ok());
        // SAFETY: sysconf has no preconditions.
        let (tick, page) = unsafe {
            (
                libc::sysconf(libc::_SC_CLK_TCK),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        let (tick, page) = (u64::try_from(tick).ok()?, u64::try_from(page).ok()?);
        Some(Stat {
            pgrp: i32::try_from(at(5)?).ok()?,
            cpu_ns: (at(14)? + at(15)?) * 1_000_000_000 / tick.max(1),
            rss: at(24)? * page,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    /// A child killed and reaped however the test ends.
    struct Child(std::process::Child);

    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn(argv: &[&str], group: i32) -> Child {
        let child = std::process::Command::new(argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(group)
            .spawn()
            .expect("spawn a child");
        let child = Child(child);
        let pid = child.0.id();
        shux_testkit::wait_until("the child to exec and have resident pages", || {
            crate::procinfo::argv(pid).is_some_and(|args| {
                args.iter()
                    .map(std::ffi::OsString::as_os_str)
                    .eq(argv.iter().map(std::ffi::OsStr::new))
            }) && usage(pid as i32).is_some_and(|u| u.rss > 0)
        });
        child
    }

    /// A shell spinning on one core.
    const BUSY: &[&str] = &["/bin/bash", "-c", "while :; do :; done"];

    fn busy(group: i32) -> Child {
        spawn(BUSY, group)
    }

    /// The executable `pid` runs.
    fn exe(pid: i32) -> Option<std::path::PathBuf> {
        #[cfg(target_os = "macos")]
        {
            let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: `buf` is as long as the size passed and outlives the call.
            let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
            buf.truncate(usize::try_from(n).ok().filter(|&n| n > 0)?);
            Some(std::path::PathBuf::from(String::from_utf8(buf).ok()?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            std::fs::read_link(format!("/proc/{pid}/exe")).ok()
        }
    }

    /// The busy child is, once it runs, still the program it was spawned
    /// as: macOS's `/bin/sh` execs the selected shell, and a read during that
    /// exec sees the task's CPU time with no resident pages.
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn the_busy_child_runs_the_program_it_was_spawned_as() {
        let child = busy(0);
        let pid = child.0.id() as i32;
        shux_testkit::wait_for("the child to use 50ms of CPU", || {
            usage(pid)
                .is_some_and(|u| u.cpu_ns >= 50_000_000)
                .then_some(())
        });
        let spawned = std::fs::canonicalize(BUSY[0]).expect("the spawned program");
        let runs = exe(pid).and_then(|p| std::fs::canonicalize(p).ok());
        assert_eq!(runs.as_deref(), Some(spawned.as_path()));
    }

    /// A busy child in its own group reads as using CPU on the second read,
    /// and never on the first.
    #[test]
    fn a_busy_group_reads_as_busy_from_its_second_read() {
        let child = busy(0);
        let pid = child.0.id() as i32;
        let group = vec![pid];
        let mut s = Sampler::default();
        let first = s.sample(std::slice::from_ref(&group));
        assert_eq!(first[0].cpu_pct, None, "no previous read yet");
        assert!(first[0].rss_bytes > 0, "{first:?}");
        // Whatever share of a core the scheduler gives it: once its CPU time
        // has grown past the first read's, the next read is above zero.
        let base = s
            .last
            .values()
            .next()
            .map(|&(ns, _)| ns)
            .expect("a baseline");
        shux_testkit::wait_for("the loop to use CPU after the first read", || {
            usage(pid).is_some_and(|u| u.cpu_ns > base).then_some(())
        });
        let busy = s.sample(std::slice::from_ref(&group))[0];
        assert!(busy.cpu_pct.is_some_and(|p| p > 0.0), "{busy:?}");
        drop(child);
        assert!(busy.rss_bytes > 0, "{busy:?}");
        // Gone: nothing read, nothing remembered.
        let gone = s.sample(std::slice::from_ref(&group));
        assert_eq!(gone[0].rss_bytes, 0);
        assert!(s.last.is_empty());
    }

    /// `fg` brings a job that ran elsewhere into a pane's groups: what it used
    /// before then is not this window's.
    #[test]
    fn a_job_brought_to_the_front_counts_only_from_then() {
        let lead = spawn(&["sleep", "600"], 0);
        let job = busy(0);
        let job_pid = job.0.id() as i32;
        shux_testkit::wait_for("the job to use a second of CPU", || {
            usage(job_pid)
                .is_some_and(|u| u.cpu_ns >= 1_000_000_000)
                .then_some(())
        });
        let shell = lead.0.id() as i32;
        let mut s = Sampler::default();
        s.sample(&[vec![shell]]);
        let load = s.sample(&[vec![shell, job_pid]])[0];
        // One busy thread cannot use more than one core.
        assert!(load.cpu_pct.is_none_or(|p| p <= 100.0), "{load:?}");
    }

    /// A shell loop starts a new child every pass; the group keeps a reading.
    #[test]
    fn a_process_joining_the_group_keeps_its_reading() {
        let lead = spawn(&["sleep", "600"], 0);
        let group = vec![lead.0.id() as i32];
        let mut s = Sampler::default();
        assert_eq!(s.sample(std::slice::from_ref(&group))[0].cpu_pct, None);
        let joined = spawn(&["sleep", "600"], group[0]);
        let load = s.sample(std::slice::from_ref(&group))[0];
        assert!(s.last.keys().any(|&(pid, _)| pid == joined.0.id() as i32));
        assert!(load.cpu_pct.is_some(), "{load:?}");
    }

    /// A previous read up to `secs` back, on a start clock reading `clock`
    /// with `per_sec` ticks a second: its age and its clock reading.
    fn window_before(clock: u64, per_sec: u64, secs: u64) -> (std::time::Duration, u64) {
        let ticks = (secs * per_sec).min(clock);
        (
            std::time::Duration::from_secs_f64(ticks as f64 / per_sec as f64),
            clock - ticks,
        )
    }

    /// Linux's start clock counts from boot: a host up for less than the
    /// window (a fresh CI runner) still gets a read before the child.
    #[test]
    fn the_previous_read_is_never_before_boot() {
        let (per_sec, up) = (100, 50 * 100);
        let (window, was) = window_before(up, per_sec, 100);
        assert_eq!(was, 0);
        assert_eq!(window, std::time::Duration::from_secs(50));
        let (window, was) = window_before(1_000 * per_sec, per_sec, 100);
        assert_eq!((window.as_secs(), was), (100, 900 * per_sec));
    }

    /// A process that started long after the previous read reads its own
    /// rate, over the time it has lived, not over the whole window.
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn a_process_started_in_the_window_reads_over_its_own_life() {
        #[cfg(target_os = "macos")]
        let per_sec: u64 = 1_000_000;
        #[cfg(target_os = "linux")]
        // SAFETY: sysconf has no preconditions.
        let per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        let clock = crate::procinfo::start_clock().expect("a start clock");
        let (window, was) = window_before(clock, per_sec, 100);
        let mut s = Sampler {
            prev: Some((
                // why: a previous-read instant handed in as data, up to 100 s back; only the child's own life is measured
                // ast-grep-ignore: test-wall-clock-unit
                Instant::now()
                    .checked_sub(window)
                    .expect("an instant within uptime"),
                Some(was),
            )),
            ..Sampler::default()
        };
        let born = Instant::now();
        let child = busy(0);
        let pid = child.0.id() as i32;
        let used = shux_testkit::wait_for("the child to use 300ms of CPU", || {
            usage(pid).map(|u| u.cpu_ns).filter(|&ns| ns >= 300_000_000)
        });
        let load = s.sample(&[vec![pid]])[0];
        // Its CPU over at most the time it lived (plus a start-clock tick
        // either side), however small a share it got; over the window it
        // would be `used` over 100 s.
        // why: an upper bound on the child's life, so a slow run only lowers the floor
        // ast-grep-ignore: test-wall-clock-unit
        let life = born.elapsed() + std::time::Duration::from_millis(20);
        let floor = used as f64 * 100.0 / life.as_nanos() as f64;
        assert!(
            load.cpu_pct.is_some_and(|p| p >= floor),
            "{load:?} under {floor:.1}% ({used} ns over {life:?})"
        );
    }
}
