//! What the OS says about another process: its exact launch argv, its parent,
//! its owner and when it started.
//!
//! OSC 7577 trust decisions read these, so argv must keep its element
//! boundaries: `ps` joins the elements with spaces, which loses them.

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

/// Wait for the recorded process to exit. Register first and then recheck
/// its identity so a reused PID cannot make us wait for its successor.
pub(crate) async fn wait_for_exit(
    pid: u32,
    budget: std::time::Duration,
    still_ours: impl Fn() -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    if !still_ours() {
        return true;
    }
    let event = exit_fd(pid).ok().and_then(|fd| {
        // SAFETY: OwnedFd guarantees an open, stable descriptor until drop.
        unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
        }
        .ok()
    });
    if !still_ours() {
        return true;
    }
    if let Some(event) = event {
        while let Ok(Ok(mut ready)) = tokio::time::timeout_at(deadline, event.readable()).await {
            match exit_observed(ready.get_inner().as_fd()) {
                Ok(true) => return true,
                Ok(false) => ready.clear_ready(),
                Err(_) => break,
            }
        }
    }

    // Older kernels or a caller without watch permission can still observe
    // the original process's identity changing.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while still_ours() {
        if tokio::time::timeout_at(deadline, tick.tick())
            .await
            .is_err()
        {
            return !still_ours();
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn exit_fd(pid: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    let pid = libc::pid_t::try_from(pid).map_err(std::io::Error::other)?;
    // SAFETY: pidfd_open takes a PID and zero flags and returns an owned fd.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful syscall returned a new descriptor.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) })
}

#[cfg(target_os = "macos")]
fn exit_fd(pid: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    // SAFETY: kqueue takes no arguments and returns an owned descriptor.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: kqueue returned a new descriptor.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    nix::fcntl::fcntl(
        &fd,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )?;
    let event = libc::kevent {
        ident: pid as _,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: event describes one change. There is no output buffer.
    if unsafe {
        libc::kevent(
            fd.as_raw_fd(),
            &event,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}

#[cfg(target_os = "linux")]
fn exit_observed(fd: BorrowedFd<'_>) -> std::io::Result<bool> {
    let mut interest = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: this zero-time poll accesses only one initialized pollfd.
    if unsafe { libc::poll(&mut interest, 1, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(interest.revents & (libc::POLLIN | libc::POLLHUP) != 0)
}

#[cfg(target_os = "macos")]
fn exit_observed(fd: BorrowedFd<'_>) -> std::io::Result<bool> {
    let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: one writable event slot, a valid nonblocking timeout, and no input changes.
    let count = unsafe {
        libc::kevent(
            fd.as_raw_fd(),
            std::ptr::null(),
            0,
            event.as_mut_ptr(),
            1,
            &timeout,
        )
    };
    match count {
        -1 => Err(std::io::Error::last_os_error()),
        // SAFETY: kevent filled the one available slot.
        1 => Ok(unsafe { event.assume_init() }.fflags & libc::NOTE_EXIT != 0),
        _ => Ok(false),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exit_fd(_pid: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exit_observed(_fd: BorrowedFd<'_>) -> std::io::Result<bool> {
    Ok(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcInfo {
    pub ppid: u32,
    pub uid: u32,
    /// Same value [`crate::lens_scratch::process_start_token`] reads, so a
    /// recycled pid never passes for the process recorded.
    pub start: u64,
}

#[cfg(target_os = "macos")]
pub(crate) fn info(pid: u32) -> Option<ProcInfo> {
    let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `bsd`, a zeroed
    // proc_bsdinfo we own.
    let ret = unsafe {
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut bsd).cast(),
            size,
        )
    };
    (ret == size).then(|| ProcInfo {
        ppid: bsd.pbi_ppid,
        uid: bsd.pbi_uid,
        start: bsd.pbi_start_tvsec * 1_000_000 + bsd.pbi_start_tvusec,
    })
}

/// The program `pid` runs, by the basename of its `argv[0]`, a login shell's
/// leading `-` dropped.
pub(crate) fn program(pid: u32) -> Option<String> {
    let argv0 = argv(pid)?.into_iter().next()?;
    let name = std::path::Path::new(&argv0)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    Some(name.trim_start_matches('-').to_owned())
}

/// The terminal `pid` runs on: its controlling terminal.
#[cfg(target_os = "macos")]
pub(crate) fn tty(pid: u32) -> Option<std::path::PathBuf> {
    let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: as in `info`.
    let ret = unsafe {
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut bsd).cast(),
            size,
        )
    };
    if ret != size || bsd.e_tdev == u32::MAX {
        return None;
    }
    // SAFETY: devname returns NULL or a NUL-terminated name in a static
    // buffer, copied out at once; this process reads it from one thread.
    let name = unsafe { libc::devname(bsd.e_tdev as libc::dev_t, libc::S_IFCHR) };
    if name.is_null() {
        return None;
    }
    // SAFETY: non-null, NUL-terminated (above).
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_str().ok()?;
    Some(std::path::Path::new("/dev").join(name))
}

/// The terminal `pid` runs on: the first of its stdin, stdout and stderr
/// that is one.
#[cfg(target_os = "linux")]
pub(crate) fn tty(pid: u32) -> Option<std::path::PathBuf> {
    (0..3).find_map(|fd| {
        let path = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
        let s = path.to_str()?;
        (s.starts_with("/dev/pts/") || s.starts_with("/dev/tty")).then_some(path)
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn tty(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn info(pid: u32) -> Option<ProcInfo> {
    use std::os::unix::fs::MetadataExt as _;
    let dir = format!("/proc/{pid}");
    let uid = std::fs::metadata(&dir).ok()?.uid();
    let stat = std::fs::read_to_string(format!("{dir}/stat")).ok()?;
    // Fields after comm start past its LAST ')': state, ppid, … starttime (22).
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let ppid = fields.nth(1)?.parse().ok()?;
    let start = fields.nth(17)?.parse().ok()?;
    Some(ProcInfo { ppid, uid, start })
}

#[cfg(target_os = "linux")]
pub(crate) fn argv(pid: u32) -> Option<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt as _;
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let body = raw.strip_suffix(&[0])?;
    Some(
        body.split(|&b| b == 0)
            .map(|a| OsString::from_vec(a.to_vec()))
            .collect(),
    )
}

/// `KERN_PROCARGS2`: argc, the exec path, NUL padding, then argc
/// NUL-terminated arguments (the environment follows; it is never read).
#[cfg(target_os = "macos")]
pub(crate) fn argv(pid: u32) -> Option<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        i32::try_from(pid).ok()?,
    ];
    let mut len: libc::size_t = 0;
    // SAFETY: a null buffer asks sysctl only for the size it needs.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len < 4 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` holds `len` writable bytes and sysctl writes at most that.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buf.truncate(len);
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &buf[4..];
    let exec_end = rest.iter().position(|&b| b == 0)?;
    let mut args = rest[exec_end..]
        .iter()
        .position(|&b| b != 0)
        .map(|s| &rest[exec_end + s..])?;
    let mut out = Vec::with_capacity(argc);
    for _ in 0..argc {
        let end = args.iter().position(|&b| b == 0)?;
        out.push(OsString::from_vec(args[..end].to_vec()));
        args = &args[end + 1..];
    }
    Some(out)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn info(_pid: u32) -> Option<ProcInfo> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn argv(_pid: u32) -> Option<Vec<OsString>> {
    None
}

/// Whether any child process in `leader_pid`'s session/tty is currently
/// stopped (e.g. suspended via Ctrl-Z).
#[cfg(target_os = "macos")]
pub(crate) fn has_stopped_child(leader_pid: u32) -> bool {
    // SAFETY: libc::proc_bsdinfo is a C POD struct where all-zero bits is valid.
    let mut leader_bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let Ok(leader_i32) = i32::try_from(leader_pid) else {
        return false;
    };
    // SAFETY: proc_pidinfo writes at most `size` bytes into `leader_bsd`.
    let ret = unsafe {
        libc::proc_pidinfo(
            leader_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut leader_bsd).cast(),
            size,
        )
    };
    if ret != size || leader_bsd.e_tdev == u32::MAX {
        return false;
    }
    let tty_dev = leader_bsd.e_tdev;
    // SAFETY: passing null buffer queries the number of PIDs.
    let bytes_needed = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if bytes_needed <= 0 {
        return false;
    }
    let count = (bytes_needed as usize) + 64;
    let mut pids = vec![0 as libc::pid_t; count];
    // SAFETY: `pids` holds `count` elements.
    let actual = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if actual <= 0 {
        return false;
    }
    for &pid in &pids[..(actual as usize).min(pids.len())] {
        if pid <= 0 || pid == leader_i32 {
            continue;
        }
        // SAFETY: libc::proc_bsdinfo is a C POD struct where all-zero bits is valid.
        let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let r = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bsd).cast(), size)
        };
        // SSTOP = 4 on Darwin (sys/proc.h).
        if r == size && bsd.e_tdev == tty_dev && bsd.pbi_status == 4 {
            return true;
        }
    }
    false
}

/// Whether any child process on `leader_pid`'s controlling tty is stopped
/// (`'T'` in `/proc/<pid>/stat`, e.g. suspended via Ctrl-Z).
#[cfg(target_os = "linux")]
pub(crate) fn has_stopped_child(leader_pid: u32) -> bool {
    let stat_tty_and_state = |pid: u32| -> Option<(char, i32)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        let state = fields.next()?.chars().next()?;
        let tty_nr: i32 = fields.nth(3)?.parse().ok()?;
        Some((state, tty_nr))
    };
    let Some((_, leader_tty)) = stat_tty_and_state(leader_pid) else {
        return false;
    };
    if leader_tty == 0 {
        return false;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == leader_pid {
            continue;
        }
        if let Some((state, tty_nr)) = stat_tty_and_state(pid)
            && tty_nr == leader_tty
            && state == 'T'
        {
            return true;
        }
    }
    false
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn has_stopped_child(_leader_pid: u32) -> bool {
    false
}

/// Now, on the clock [`ProcInfo::start`] is read on.
#[cfg(target_os = "macos")]
pub(crate) fn start_clock() -> Option<u64> {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(d.as_micros()).ok()
}

/// Now, on the clock [`ProcInfo::start`] is read on: clock ticks since boot.
#[cfg(target_os = "linux")]
pub(crate) fn start_clock() -> Option<u64> {
    let up = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = up.split_whitespace().next()?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (tick > 0).then_some((secs * tick as f64) as u64)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn start_clock() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn exit_notification_arrives_before_the_parent_reaps() {
        let mut child = Child(Command::new("sleep").arg("300").spawn().expect("spawn"));
        let pid = child.0.id();
        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let watcher = tokio::spawn({
            let ready = ready.clone();
            async move {
                let registered = std::cell::Cell::new(false);
                wait_for_exit(pid, shux_testkit::BUDGET, move || {
                    if registered.replace(true) {
                        ready.notify_one();
                    }
                    true
                })
                .await
            }
        });
        tokio::time::timeout(shux_testkit::BUDGET, ready.notified())
            .await
            .expect("register the process watcher");
        child.0.kill().expect("end the child");
        assert!(watcher.await.expect("join the watcher"));
        assert!(
            !child
                .0
                .wait()
                .expect("reap only after notification")
                .success()
        );
    }

    #[test]
    fn argv_keeps_element_boundaries_and_reads_the_parent() {
        // `sleep` would read these as durations; `sh -c` ignores what follows
        // its script, so the process stays put with exactly this argv.
        let child = Child(
            Command::new("/bin/sh")
                .arg0("claude")
                .args(["-c", "read _", "a b", "", "--model=opus"])
                .stdin(Stdio::piped())
                .spawn()
                .expect("spawn sh"),
        );
        let pid = child.0.id();
        let want: Vec<OsString> = ["claude", "-c", "read _", "a b", "", "--model=opus"]
            .iter()
            .map(OsString::from)
            .collect();
        let got =
            shux_testkit::wait_for("child argv readable", || argv(pid).filter(|a| a == &want));
        assert_eq!(got, want);
        let me = info(pid).expect("child info");
        assert_eq!(me.ppid, std::process::id());
        // SAFETY: geteuid has no preconditions.
        assert_eq!(me.uid, unsafe { libc::geteuid() });
        assert_eq!(
            Some(me.start),
            crate::lens_scratch::process_start_token(pid)
        );
    }

    #[test]
    fn a_gone_process_reads_as_none() {
        let mut child = Command::new("/usr/bin/true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap true");
        assert_eq!(info(pid), None);
        assert_eq!(argv(pid), None);
    }
}
