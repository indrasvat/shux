//! Process-group cleanup. A zombie can pin a group without being able to fork.

/// Whether a group contains a member that can still execute. An inspection
/// error is treated as a live member so it cannot authorize cleanup.
#[cfg(target_os = "linux")]
pub fn has_live_members(pgid: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    let read = |stat: &std::path::Path| -> Option<(bool, u32)> {
        let stat = std::fs::read_to_string(stat).ok()?;
        let (state, group) = stat_state_and_pgrp(&stat)?;
        Some((!matches!(state, "Z" | "X" | "x"), group))
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<u32>().is_ok())
            && read(&entry.path().join("stat")).is_some_and(|(live, group)| {
                // A thread-group leader can exit while other threads run.
                group == pgid
                    && (live
                        || std::fs::read_dir(entry.path().join("task")).is_ok_and(|tasks| {
                            tasks.flatten().any(|task| {
                                read(&task.path().join("stat"))
                                    .is_some_and(|(live, group)| live && group == pgid)
                            })
                        }))
            })
    })
}

#[cfg(target_os = "linux")]
fn stat_state_and_pgrp(stat: &str) -> Option<(&str, u32)> {
    let (_, tail) = stat.rsplit_once(')')?;
    let mut fields = tail.split_ascii_whitespace();
    let state = fields.next()?;
    let group = fields.nth(1)?.parse().ok()?;
    Some((state, group))
}

#[cfg(target_os = "macos")]
pub fn has_live_members(pgid: u32) -> bool {
    use nix::libc;

    const PROC_PGRP_ONLY: u32 = 2;
    let mut members = vec![0; 32];
    loop {
        let Ok(size) = libc::c_int::try_from(members.len() * size_of::<libc::pid_t>()) else {
            return true;
        };
        // SAFETY: errno is thread-local and the output buffer holds `size` writable bytes.
        let bytes = unsafe {
            *libc::__error() = 0;
            libc::proc_listpids(PROC_PGRP_ONLY, pgid, members.as_mut_ptr().cast(), size)
        };
        if bytes < 0 || (bytes == 0 && nix::errno::Errno::last_raw() != 0) {
            return true;
        }
        if bytes < size {
            members.truncate(bytes as usize / size_of::<libc::pid_t>());
            break;
        }
        members.resize(members.len() * 2, 0);
    }
    members.into_iter().filter(|&pid| pid > 0).any(|pid| {
        // SAFETY: proc_bsdinfo is a C buffer and the reported size is checked.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the output buffer is an initialized proc_bsdinfo of `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if read == size {
            return info.pbi_pgid == pgid && info.pbi_status != libc::SZOMB;
        }
        match nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid))) {
            Ok(group) => group.as_raw() as u32 == pgid,
            Err(err) => err != nix::errno::Errno::ESRCH,
        }
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn has_live_members(_pgid: u32) -> bool {
    true
}

/// Kill members still running in a group whose leader the caller has not
/// reaped. Keeping that leader pinned is required for every signal.
pub async fn sweep_pinned_group(pgid: u32, deadline: tokio::time::Instant) -> bool {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let Some(group) = i32::try_from(pgid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    let sweep = async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if killpg(Pid::from_raw(group), Signal::SIGKILL) == Err(nix::errno::Errno::ESRCH) {
                return;
            }
            if matches!(
                tokio::task::spawn_blocking(move || has_live_members(pgid)).await,
                Ok(false)
            ) {
                return;
            }
        }
    };
    tokio::time::timeout_at(deadline, sweep).await.is_ok()
}

/// Wait for the kernel to report the process group gone, including zombies.
pub async fn wait_until_empty(pgid: u32, deadline: tokio::time::Instant) -> bool {
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;

    let Some(group) = i32::try_from(pgid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    let mut poll = tokio::time::interval(std::time::Duration::from_millis(20));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if killpg(Pid::from_raw(group), None) == Err(nix::errno::Errno::ESRCH) {
            return true;
        }
        if tokio::time::timeout_at(deadline, poll.tick())
            .await
            .is_err()
        {
            return false;
        }
    }
}

/// Synchronous counterpart for a supervisor thread that owns the child.
pub fn sweep_pinned_group_blocking(pgid: u32, deadline: std::time::Instant) -> bool {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let Some(group) = i32::try_from(pgid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    loop {
        if killpg(Pid::from_raw(group), Signal::SIGKILL) == Err(nix::errno::Errno::ESRCH)
            || !has_live_members(pgid)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "observe a pinned group on a supervisor thread"
        )]
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn proc_stat_fields_are_read_past_a_hostile_comm() {
        use super::stat_state_and_pgrp as parse;
        assert_eq!(parse("4242 (a) Z 1 7) S 1 777 777 0 -1"), Some(("S", 777)));
        assert_eq!(parse("4242 (sh) Z 1 777 777 0"), Some(("Z", 777)));
        assert_eq!(parse("garbage"), None);
        assert_eq!(parse("1 (x) S 1"), None);
    }
}
