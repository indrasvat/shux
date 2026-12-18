//! Every daemon of this user on this machine, found without knowing its
//! runtime directory: each keeps an entry in one private directory.
//!
//! Every operation goes through the directory's pinned fd, so nothing a path
//! lookup could be raced into is ever followed. A daemon holds `flock` on its
//! `<instance>.lock` for life: a reader that can take it knows the daemon has
//! gone. An entry carries endpoint metadata and counts, never pane content. A
//! client connecting to an entry's socket still checks the peer's uid and the
//! instance it answers with.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg, OFlag, openat, renameat};
use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use serde::{Deserialize, Serialize};

static INSTANCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// This daemon process's id, drawn once: a restarted daemon has another, so a
/// watcher knows its event `seq` started again.
pub fn instance() -> &'static str {
    &INSTANCE
}

/// One daemon, as it describes itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub instance: String,
    pub pid: u32,
    pub version: String,
    pub socket: PathBuf,
    pub runtime_dir: PathBuf,
    pub label: String,
    /// Unix milliseconds.
    pub started_at: u64,
    #[serde(default)]
    pub counts: Counts,
}

/// How many panes need a person, by group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub need: u32,
    pub fail: u32,
    pub done: u32,
}

/// What a scan made of one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scanned {
    /// Every check passed; still check the peer's uid and instance on connect.
    Live(Entry),
    /// Its daemon has gone (its lock was free); the entry was removed.
    Gone(Entry),
    /// Not to be trusted, and left alone.
    Refused { name: String, why: String },
}

/// The live entries whose daemon serves `socket` (the same file, however
/// spelled); empty once it stops.
pub fn serving(scanned: Vec<Scanned>, socket: &Path) -> Vec<Scanned> {
    use std::os::unix::fs::MetadataExt as _;
    let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let wanted = id(socket);
    scanned
        .into_iter()
        .filter(|s| matches!(s, Scanned::Live(e) if wanted.is_some() && id(&e.socket) == wanted))
        .collect()
}

/// Why a reader named by `--socket` has nothing to read.
pub fn none_serves(socket: &Path) -> String {
    format!("no running daemon of yours serves {}", socket.display())
}

/// `$SHUX_REGISTRY_DIR` (absolute, or an error), else
/// `$XDG_STATE_HOME/shux/daemons`, else `~/.local/state/shux/daemons`: one
/// place per user, whatever runtime directory or `TMPDIR` a daemon has.
pub fn default_dir() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("SHUX_REGISTRY_DIR").filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dir.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SHUX_REGISTRY_DIR={} is not an absolute path",
                    dir.display()
                ),
            ));
        }
        return Ok(dir);
    }
    crate::workspace_store::state_root()
        .map(|root| root.join("daemons"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no HOME to keep the daemon registry in",
            )
        })
}

fn me() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn errno(e: Errno) -> io::Error {
    io::Error::from_raw_os_error(e as i32)
}

const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_RDONLY);

/// The registry directory, pinned.
#[derive(Debug)]
pub struct Registry {
    dir: OwnedFd,
    path: PathBuf,
}

/// This daemon's place in the registry: its lock, held until dropped.
#[derive(Debug)]
pub struct Registration {
    _lock: Flock<File>,
    instance: String,
}

impl Registry {
    /// Open (creating it if need be) the registry at `path`. Its parent must
    /// be ours or root's and writable by no one else unless sticky (`/tmp`);
    /// `path` itself a real directory of ours with mode 0700.
    pub fn open(path: &Path) -> io::Result<Self> {
        let refuse = |why: String| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("daemon registry {}: {why}", path.display()),
            )
        };
        let parent_path = path
            .parent()
            .ok_or_else(|| refuse("has no parent".into()))?;
        let name = path
            .file_name()
            .ok_or_else(|| refuse("has no name".into()))?;
        std::fs::create_dir_all(parent_path)?;
        let parent = nix::fcntl::open(
            parent_path,
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
            Mode::empty(),
        )
        .map_err(|e| match e {
            Errno::ENOTDIR => refuse("its parent is not a directory".into()),
            e => errno(e),
        })?;
        let p = fstat(parent.as_fd()).map_err(errno)?;
        let mode = p.st_mode as u32;
        let shared = mode & 0o022 != 0 && mode & 0o1000 == 0;
        if (p.st_uid != me() && p.st_uid != 0) || shared {
            return Err(refuse(format!(
                "its parent is owned by uid {} with mode {:o}; want ours, not writable by others",
                p.st_uid,
                mode & 0o7777
            )));
        }
        match mkdirat(parent.as_fd(), name, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(errno(e)),
        }
        let dir = openat(parent.as_fd(), name, DIR_FLAGS, Mode::empty()).map_err(|e| match e {
            Errno::ELOOP | Errno::ENOTDIR => refuse("not a directory".into()),
            e => errno(e),
        })?;
        let d = fstat(dir.as_fd()).map_err(errno)?;
        if d.st_uid != me() {
            return Err(refuse(format!("owned by uid {}, not {}", d.st_uid, me())));
        }
        if d.st_mode as u32 & 0o077 != 0 {
            return Err(refuse(format!(
                "mode {:o} lets others in; want 700",
                d.st_mode as u32 & 0o777
            )));
        }
        if d.st_mode as u32 & 0o300 != 0o300 {
            return Err(refuse(
                "is not writable, so no daemon can register in it".into(),
            ));
        }
        Ok(Self {
            dir,
            path: path.to_owned(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_in(&self, name: &str, flags: OFlag, mode: Mode) -> io::Result<File> {
        let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        Ok(File::from(
            openat(self.dir.as_fd(), name, flags, mode).map_err(errno)?,
        ))
    }

    fn unlink(&self, name: &str) {
        let _ = unlinkat(self.dir.as_fd(), name, UnlinkatFlags::NoRemoveDir);
    }

    /// Take this daemon's lock and write its entry. The lock comes first, so
    /// an entry a reader can see always has a lock to test.
    pub fn register(&self, entry: &Entry) -> io::Result<Registration> {
        let lock = self.open_in(
            &format!("{}.lock", entry.instance),
            OFlag::O_CREAT | OFlag::O_RDWR,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| errno(e))?;
        self.write(entry)?;
        Ok(Registration {
            _lock: lock,
            instance: entry.instance.clone(),
        })
    }

    /// Replace the entry: a private temp file renamed over it.
    pub fn write(&self, entry: &Entry) -> io::Result<()> {
        let tmp = format!(".{}.tmp", entry.instance);
        self.unlink(&tmp);
        let mut file = self.open_in(
            &tmp,
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;
        let bytes = serde_json::to_vec(entry).map_err(io::Error::other)?;
        let written = file.write_all(&bytes).and_then(|()| {
            renameat(
                self.dir.as_fd(),
                tmp.as_str(),
                self.dir.as_fd(),
                format!("{}.json", entry.instance).as_str(),
            )
            .map_err(errno)
        });
        if written.is_err() {
            self.unlink(&tmp);
        }
        written
    }

    /// Remove this daemon's entry, then its lock.
    pub fn unregister(&self, registration: Registration) {
        self.unlink(&format!("{}.json", registration.instance));
        self.unlink(&format!("{}.lock", registration.instance));
    }

    /// Every entry, checked; those of daemons that have gone are removed,
    /// with any temp file they left.
    pub fn scan(&self) -> io::Result<Vec<Scanned>> {
        let listing = openat(self.dir.as_fd(), ".", DIR_FLAGS, Mode::empty()).map_err(errno)?;
        let mut names = Vec::new();
        for item in nix::dir::Dir::from_fd(listing).map_err(errno)? {
            let item = item.map_err(errno)?;
            names.push(item.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        let mut out = Vec::new();
        for name in &names {
            if let Some(instance) = name.strip_suffix(".json") {
                out.extend(self.scan_one(name, instance));
            } else if let Some(instance) =
                name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp"))
                && matches!(self.lock(instance), Lock::Free)
            {
                self.unlink(name);
            }
        }
        Ok(out)
    }

    /// Whether a daemon holds `instance`'s lock. The probe is shared, so two
    /// scans never take each other's probe for a daemon.
    fn lock(&self, instance: &str) -> Lock {
        let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK;
        let file = match self.open_in(&format!("{instance}.lock"), flags, Mode::empty()) {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(Errno::ENOENT as i32) => return Lock::Free,
            Err(_) => return Lock::Unusable("its lock cannot be opened"),
        };
        match fstat(file.as_fd()) {
            Ok(st) if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG => {}
            _ => return Lock::Unusable("its lock is not a regular file"),
        }
        match Flock::lock(file, FlockArg::LockSharedNonblock) {
            Ok(_) => Lock::Free,
            Err((_, Errno::EWOULDBLOCK)) => Lock::Held,
            Err(_) => Lock::Unusable("its lock cannot be tested"),
        }
    }

    /// `None` when the entry went away while being read.
    fn scan_one(&self, name: &str, instance: &str) -> Option<Scanned> {
        let refused = |why: &str| {
            Some(Scanned::Refused {
                name: name.to_owned(),
                why: why.to_owned(),
            })
        };
        let file = match self.open_in(name, OFlag::O_RDONLY | OFlag::O_NONBLOCK, Mode::empty()) {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(Errno::ENOENT as i32) => return None,
            Err(e) if e.raw_os_error() == Some(Errno::ELOOP as i32) => {
                return refused("not a regular file");
            }
            Err(_) => return refused("unreadable"),
        };
        let Ok(st) = fstat(file.as_fd()) else {
            return refused("unreadable");
        };
        if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return refused("not a regular file");
        }
        if st.st_uid != me() {
            return refused("not ours");
        }
        let mut text = String::new();
        let parsed = (&file)
            .take(64 << 10)
            .read_to_string(&mut text)
            .ok()
            .and_then(|_| serde_json::from_str::<Entry>(&text).ok());
        let Some(entry) = parsed else {
            return refused("unreadable");
        };
        if entry.instance != instance {
            return refused("names another instance");
        }
        match self.lock(instance) {
            Lock::Held => {}
            Lock::Unusable(why) => return refused(why),
            Lock::Free => {
                self.unlink(name);
                self.unlink(&format!("{instance}.lock"));
                return Some(Scanned::Gone(entry));
            }
        }
        if !entry.socket.is_absolute() {
            return refused("its socket is not an absolute path");
        }
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        match std::fs::symlink_metadata(&entry.socket) {
            Ok(m) if m.file_type().is_socket() && m.uid() == me() => Some(Scanned::Live(entry)),
            // A stopping daemon removes its socket before it leaves.
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            _ => refused("its socket is not a socket of ours"),
        }
    }
}

enum Lock {
    Held,
    Free,
    Unusable(&'static str),
}

/// What the daemon tells its entry's one writer, in order.
enum Note {
    Counts(Counts),
    Leave(std::sync::mpsc::Sender<()>),
}

type Notes = (
    std::sync::mpsc::Sender<Note>,
    std::sync::Mutex<Option<std::sync::mpsc::Receiver<Note>>>,
);

/// Open before the daemon joins, so counts from before then wait for it.
static NOTES: LazyLock<Notes> = LazyLock::new(|| {
    let (tx, rx) = std::sync::mpsc::channel();
    (tx, std::sync::Mutex::new(Some(rx)))
});

static LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Name this daemon after `socket`, before anything asks for its label.
pub fn name(socket: &Path) {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let _ = LABEL.set(label_for(xdg.as_deref(), socket));
}

/// This daemon's label, the same in its entry and its replies.
pub fn own_label() -> String {
    LABEL.get().cloned().unwrap_or_else(|| "default".into())
}

/// Register this daemon, serving `socket`, from a thread that then owns its
/// entry. A registry that cannot be used is logged and left: the daemon
/// serves without being discoverable.
pub fn join(socket: &Path, runtime_dir: &Path) {
    join_in(default_dir(), socket, runtime_dir)
}

fn join_in(dir: io::Result<PathBuf>, socket: &Path, runtime_dir: &Path) {
    let taken = NOTES.1.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(notes) = taken else { return };
    name(socket);
    let (socket, runtime_dir) = (socket.to_owned(), runtime_dir.to_owned());
    let spawned = std::thread::Builder::new()
        .name("shux-registry".into())
        .spawn(move || keep_entry(dir, &socket, &runtime_dir, &notes));
    if let Err(e) = spawned {
        tracing::error!(error = %e, "daemon registry: no writer; this daemon is not discoverable");
    }
}

fn keep_entry(
    dir: io::Result<PathBuf>,
    socket: &Path,
    runtime_dir: &Path,
    notes: &std::sync::mpsc::Receiver<Note>,
) {
    let joined = dir
        .and_then(|dir| Registry::open(&dir))
        .and_then(|registry| {
            let entry = Entry {
                instance: instance().to_owned(),
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                socket: std::path::absolute(socket)?,
                runtime_dir: runtime_dir.to_owned(),
                label: own_label(),
                started_at: crate::attention::now_ms(),
                counts: Counts::default(),
            };
            let registration = registry.register(&entry)?;
            Ok((registry, entry, registration))
        });
    let mut own = joined
        .inspect_err(|e| {
            tracing::error!(error = %e, "daemon registry unavailable; this daemon is not discoverable");
        })
        .ok();
    let write = |counts| match own.as_mut() {
        Some((registry, entry, _)) if entry.counts != counts => {
            let next = Entry {
                counts,
                ..entry.clone()
            };
            registry.write(&next)?;
            *entry = next;
            Ok(())
        }
        _ => Ok(()),
    };
    let done = follow(notes, write, std::time::Duration::from_secs(1));
    if let Some((registry, _, registration)) = own.take() {
        registry.unregister(registration);
    }
    if let Some(done) = done {
        let _ = done.send(());
    }
}

/// Write the newest counts through `write`, retrying one that failed every
/// `retry` until it lands or newer ones replace it. Returns `Leave`'s ack.
fn follow(
    notes: &std::sync::mpsc::Receiver<Note>,
    mut write: impl FnMut(Counts) -> io::Result<()>,
    retry: std::time::Duration,
) -> Option<std::sync::mpsc::Sender<()>> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut unwritten = None;
    loop {
        let note = match unwritten {
            Some(_) => notes.recv_timeout(retry),
            None => notes.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match note {
            Ok(Note::Counts(counts)) => unwritten = Some(counts),
            Ok(Note::Leave(done)) => return Some(done),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
        if let Some(counts) = unwritten {
            match write(counts) {
                Ok(()) => unwritten = None,
                Err(e) => tracing::warn!(error = %e, "daemon registry: counts not written yet"),
            }
        }
    }
}

static NEED_EVERYWHERE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static NEED_READER: std::sync::Once = std::sync::Once::new();

/// Panes needing a person across this user's daemons, as the registry last
/// said. The first call starts a thread that rereads it every 2 s, so a
/// caller never touches the filesystem.
pub fn need_everywhere() -> u32 {
    NEED_READER.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("shux-need-reader".into())
            .spawn(read_need_forever);
        if let Err(e) = spawned {
            tracing::error!(error = %e, "daemon registry: no reader; the status bar counts this daemon only");
        }
    });
    NEED_EVERYWHERE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The live daemons' need, summed; 0 (this daemon only) when unreadable.
fn need_in<E>(read: &Result<Vec<Scanned>, E>) -> u32 {
    read.as_ref().map_or(0, |found| {
        found
            .iter()
            .filter_map(|s| match s {
                Scanned::Live(entry) => Some(entry.counts.need),
                _ => None,
            })
            .sum()
    })
}

fn read_need_forever() {
    let mut failing = false;
    loop {
        let read = default_dir()
            .and_then(|dir| Registry::open(&dir))
            .and_then(|registry| registry.scan());
        match &read {
            Ok(_) => failing = false,
            Err(e) if !failing => {
                failing = true;
                tracing::warn!(error = %e, "daemon registry unreadable; the status bar counts this daemon only");
            }
            Err(_) => {}
        }
        NEED_EVERYWHERE.store(need_in(&read), std::sync::atomic::Ordering::Relaxed);
        #[expect(
            clippy::disallowed_methods,
            reason = "a poll period, not a wait for a condition"
        )]
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// Record this daemon's counts in its entry, when they changed.
pub fn set_counts(counts: Counts) {
    let _ = NOTES.0.send(Note::Counts(counts));
}

/// Remove this daemon's entry and lock, at a clean stop, after every count
/// sent before it. Waits at most a second for a stuck filesystem.
pub fn leave() {
    if NOTES.1.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        return; // never joined
    }
    let (done, wait) = std::sync::mpsc::channel();
    if NOTES.0.send(Note::Leave(done)).is_ok() {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(1));
    }
}

/// A daemon's short name: its runtime directory's name without a leading
/// `shux` (`/tmp/shuxs341` → `s341`), `default` without one, and the
/// socket's name after a colon when it is not the default socket.
pub fn label_for(xdg_runtime_dir: Option<&Path>, socket: &Path) -> String {
    let base = xdg_runtime_dir
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .map(|n| match n.strip_prefix("shux") {
            Some(rest) if !rest.trim_start_matches(['-', '_']).is_empty() => {
                rest.trim_start_matches(['-', '_']).to_owned()
            }
            _ => n,
        })
        .unwrap_or_else(|| "default".into());
    match socket.file_name().and_then(|n| n.to_str()) {
        Some("shux.sock") | None => base,
        Some(other) => format!("{base}:{}", other.trim_end_matches(".sock")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn registry() -> (tempfile::TempDir, Registry) {
        let root = tempfile::tempdir().unwrap();
        let reg = Registry::open(&root.path().join("daemons")).unwrap();
        (root, reg)
    }

    fn entry(instance: &str, socket: &Path) -> Entry {
        Entry {
            instance: instance.into(),
            pid: std::process::id(),
            version: "0.0.0".into(),
            socket: socket.into(),
            runtime_dir: socket.parent().unwrap().into(),
            label: instance.into(),
            started_at: 1,
            counts: Counts {
                need: 2,
                fail: 1,
                done: 0,
            },
        }
    }

    #[test]
    fn an_unreadable_registry_leaves_no_count_from_before() {
        let s = Path::new("/tmp/a.sock");
        let found = Ok::<_, String>(vec![
            Scanned::Live(entry("a", s)),
            Scanned::Gone(entry("b", s)),
            Scanned::Live(entry("c", s)),
        ]);
        assert_eq!(need_in(&found), 4);
        assert_eq!(need_in(&Err::<Vec<Scanned>, _>("unreadable")), 0);
    }

    // flock belongs to an open file: the scan's own open of a lock this
    // process holds through a Registration conflicts like another process's.

    #[test]
    fn a_held_lock_is_live_and_a_free_one_is_gone_whatever_the_pid() {
        let (root, reg) = registry();
        let sock = root.path().join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let live = entry("a", &sock);
        let _held = reg.register(&live).unwrap();
        // Its pid is alive (ours), but nothing holds its lock: a crashed
        // daemon whose pid was reused.
        let gone = entry("b", &sock);
        drop(reg.register(&gone).unwrap());

        assert_eq!(
            reg.scan().unwrap(),
            [Scanned::Live(live.clone()), Scanned::Gone(gone)]
        );
        assert!(!reg.path().join("b.lock").exists() && !reg.path().join("b.json").exists());
        assert_eq!(reg.scan().unwrap(), [Scanned::Live(live)]);
        let mode = std::fs::metadata(reg.path().join("a.json")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_daemon_whose_socket_is_gone_is_stopping_not_refused() {
        let (root, reg) = registry();
        let stopping = entry("a", &root.path().join("gone.sock"));
        let _held = reg.register(&stopping).unwrap();
        assert_eq!(reg.scan().unwrap(), []);
        assert!(reg.path().join("a.json").exists());
    }

    #[test]
    fn an_unregistered_daemon_leaves_nothing() {
        let (root, reg) = registry();
        let sock = root.path().join("s.sock");
        let registration = reg.register(&entry("a", &sock)).unwrap();
        reg.unregister(registration);
        assert_eq!(std::fs::read_dir(reg.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_entry_that_is_not_what_it_claims_is_refused_and_kept() {
        let (root, reg) = registry();
        let sock = root.path().join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let elsewhere = Registry::open(&root.path().join("elsewhere")).unwrap();
        let x = elsewhere.register(&entry("x", &sock)).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("x.json"), reg.path().join("x.json"))
            .unwrap();
        let plain = root.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let y = reg.register(&entry("y", &plain)).unwrap();
        let z = reg.register(&entry("z", &sock)).unwrap();
        std::fs::write(reg.path().join("z.json"), "{not json").unwrap();
        let w = reg.register(&entry("w", &sock)).unwrap();
        std::fs::rename(reg.path().join("w.json"), reg.path().join("v.json")).unwrap();
        let held = [x, y, z, w];

        let why: Vec<_> = reg
            .scan()
            .unwrap()
            .into_iter()
            .map(|s| match s {
                Scanned::Refused { name, why } => format!("{name}: {why}"),
                other => panic!("trusted: {other:?}"),
            })
            .collect();
        assert_eq!(
            why,
            [
                "v.json: names another instance",
                "x.json: not a regular file",
                "y.json: its socket is not a socket of ours",
                "z.json: unreadable",
            ]
        );
        assert!(reg.path().join("x.json").symlink_metadata().is_ok());
        drop(held);
    }

    #[test]
    fn a_registry_others_can_reach_or_a_symlink_is_refused_by_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemons");
        Registry::open(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = Registry::open(&path).unwrap_err().to_string();
        assert!(
            err.contains(&path.display().to_string()) && err.contains("755"),
            "{err}"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let err = Registry::open(&link).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "{err}");

        let open = root.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = Registry::open(&open.join("daemons"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("its parent"), "{err}");
    }

    #[test]
    fn a_temp_file_a_gone_daemon_left_is_reaped() {
        let (_root, reg) = registry();
        std::fs::write(reg.path().join(".q.tmp"), "{").unwrap();
        assert_eq!(reg.scan().unwrap(), []);
        assert!(!reg.path().join(".q.tmp").exists());
    }

    #[test]
    fn labels_are_short_and_tell_sockets_apart() {
        let sock = Path::new("/x/shux.sock");
        assert_eq!(label_for(Some(Path::new("/tmp/shuxs341")), sock), "s341");
        assert_eq!(label_for(Some(Path::new("/tmp/shux-api")), sock), "api");
        assert_eq!(label_for(Some(Path::new("/tmp/work")), sock), "work");
        assert_eq!(label_for(Some(Path::new("/tmp/shux")), sock), "shux");
        assert_eq!(label_for(None, sock), "default");
        assert_eq!(label_for(None, Path::new("/x/ci.sock")), "default:ci");
    }

    fn dead(reg: &Registry, root: &Path, name: &str) -> (Entry, std::os::unix::net::UnixListener) {
        let sock = root.join(format!("{name}.sock"));
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let e = entry(name, &sock);
        drop(reg.register(&e).unwrap());
        (e, listener)
    }

    #[test]
    fn a_lock_that_is_a_fifo_is_refused_not_waited_on() {
        let (root, reg) = registry();
        let (_e, _l) = dead(&reg, root.path(), "f");
        let lock = reg.path().join("f.lock");
        std::fs::remove_file(&lock).unwrap();
        nix::unistd::mkfifo(&lock, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let path = reg.path().to_owned();
        std::thread::spawn(move || tx.send(Registry::open(&path).unwrap().scan().unwrap()));
        let scanned =
            shux_testkit::wait_for("the scan, not blocked on a FIFO", || rx.try_recv().ok());
        assert!(
            matches!(scanned.as_slice(), [Scanned::Refused { name, .. }] if name == "f.json"),
            "{scanned:?}"
        );
        assert!(lock.exists());
    }

    #[test]
    fn another_scanners_probe_does_not_make_a_gone_daemon_live() {
        let (root, reg) = registry();
        let (e, _l) = dead(&reg, root.path(), "g");
        // What a concurrent scan's probe holds.
        let probe = File::open(reg.path().join("g.lock")).unwrap();
        let _held = Flock::lock(probe, FlockArg::LockSharedNonblock).unwrap();
        assert_eq!(reg.scan().unwrap(), [Scanned::Gone(e)]);
    }

    #[test]
    fn a_lock_that_cannot_be_opened_is_refused_not_taken_for_live() {
        let (root, reg) = registry();
        let (_e, _l) = dead(&reg, root.path(), "h");
        let lock = reg.path().join("h.lock");
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(root.path().join("elsewhere"), &lock).unwrap();
        let scanned = reg.scan().unwrap();
        assert!(
            matches!(scanned.as_slice(), [Scanned::Refused { why, .. }] if why.contains("lock")),
            "{scanned:?}"
        );
    }

    #[test]
    fn a_sticky_shared_parent_is_fine_and_an_unwritable_registry_is_not() {
        let root = tempfile::tempdir().unwrap();
        let tmp = root.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o1777)).unwrap();
        Registry::open(&tmp.join("daemons")).expect("a /tmp-like parent");

        let locked = root.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = Registry::open(&locked).unwrap_err().to_string();
        assert!(err.contains("not writable"), "{err}");
    }

    #[test]
    fn a_relative_registry_dir_is_an_error_not_a_fallback() {
        // SAFETY: nextest runs each test in its own process.
        unsafe { std::env::set_var("SHUX_REGISTRY_DIR", "relative/reg") };
        let err = default_dir().unwrap_err().to_string();
        assert!(err.contains("SHUX_REGISTRY_DIR"), "{err}");
    }

    #[test]
    fn counts_that_failed_to_land_are_written_once_they_can_be() {
        let (tx, rx) = std::sync::mpsc::channel();
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = written.clone();
        let mut fail_next = true;
        let writer = std::thread::spawn(move || {
            follow(
                &rx,
                |c| {
                    log.lock().unwrap().push((c, !fail_next));
                    if std::mem::take(&mut fail_next) {
                        Err(io::Error::other("disk full"))
                    } else {
                        Ok(())
                    }
                },
                std::time::Duration::from_millis(5),
            )
        });
        let wanted = Counts {
            need: 3,
            fail: 0,
            done: 0,
        };
        tx.send(Note::Counts(wanted)).unwrap();
        shux_testkit::wait_until("the failed write retried", || {
            written.lock().unwrap().last() == Some(&(wanted, true))
        });
        let (done, _wait) = std::sync::mpsc::channel();
        tx.send(Note::Leave(done)).unwrap();
        assert!(writer.join().unwrap().is_some());
    }

    // The daemon's own entry: counts from before it joined are kept, a stop
    // right after joining removes it, and nothing written after the stop
    // brings it back.
    #[test]
    fn the_daemon_entry_follows_counts_in_order_and_ends_at_leave() {
        let (root, reg) = registry();
        let sock = root.path().join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let early = Counts {
            need: 2,
            fail: 0,
            done: 1,
        };
        set_counts(early);
        join_in(Ok(reg.path().to_owned()), &sock, root.path());
        shux_testkit::wait_until(
            "the counts sent before joining",
            || matches!(reg.scan().unwrap().as_slice(), [Scanned::Live(e)] if e.counts == early),
        );

        leave();
        assert_eq!(reg.scan().unwrap(), []);
        set_counts(Counts::default());
        assert_eq!(reg.scan().unwrap(), [], "a write after the stop revived it");
    }
}
