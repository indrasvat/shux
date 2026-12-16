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

/// `$SHUX_REGISTRY_DIR` when absolute, else `$XDG_STATE_HOME/shux/daemons`,
/// else `~/.local/state/shux/daemons`: one place per user, whatever runtime
/// directory or `TMPDIR` a daemon has.
pub fn default_dir() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("SHUX_REGISTRY_DIR").map(PathBuf::from)
        && dir.is_absolute()
    {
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
    /// be ours or root's and writable by no one else; `path` itself a real
    /// directory of ours with mode 0700.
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
        let parent = File::open(parent_path)?;
        let p = fstat(parent.as_fd()).map_err(errno)?;
        if (p.st_uid != me() && p.st_uid != 0) || p.st_mode as u32 & 0o022 != 0 {
            return Err(refuse(format!(
                "its parent is owned by uid {} with mode {:o}; want ours, not writable by others",
                p.st_uid,
                p.st_mode as u32 & 0o777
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
                out.push(self.scan_one(name, instance));
            } else if let Some(instance) =
                name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp"))
                && self.gone(instance)
            {
                self.unlink(name);
            }
        }
        Ok(out)
    }

    /// No daemon holds `instance`'s lock. Taking it is the proof, and it is
    /// held while the dead daemon's files are removed.
    fn gone(&self, instance: &str) -> bool {
        match self.open_in(&format!("{instance}.lock"), OFlag::O_RDONLY, Mode::empty()) {
            Err(e) => e.raw_os_error() == Some(Errno::ENOENT as i32),
            Ok(lock) => Flock::lock(lock, FlockArg::LockExclusiveNonblock).is_ok(),
        }
    }

    fn scan_one(&self, name: &str, instance: &str) -> Scanned {
        let refused = |why: &str| Scanned::Refused {
            name: name.to_owned(),
            why: why.to_owned(),
        };
        let file = match self.open_in(name, OFlag::O_RDONLY | OFlag::O_NONBLOCK, Mode::empty()) {
            Ok(f) => f,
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
        if self.gone(instance) {
            self.unlink(name);
            self.unlink(&format!("{instance}.lock"));
            return Scanned::Gone(entry);
        }
        if !entry.socket.is_absolute() {
            return refused("its socket is not an absolute path");
        }
        match std::fs::symlink_metadata(&entry.socket) {
            Ok(m) if is_our_socket(&m) => Scanned::Live(entry),
            _ => refused("its socket is not a socket of ours"),
        }
    }
}

/// This daemon's own entry, while it serves.
struct Board {
    registry: Registry,
    entry: std::sync::Mutex<Entry>,
    registration: std::sync::Mutex<Option<Registration>>,
}

static BOARD: std::sync::OnceLock<Board> = std::sync::OnceLock::new();

/// Register this daemon, serving `socket`. A registry that cannot be used is
/// logged and left: the daemon serves without being discoverable.
pub fn join(socket: &Path, runtime_dir: &Path) {
    let joined = default_dir()
        .and_then(|dir| Registry::open(&dir))
        .and_then(|registry| {
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            let entry = Entry {
                instance: instance().to_owned(),
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                socket: std::path::absolute(socket)?,
                runtime_dir: runtime_dir.to_owned(),
                label: label_for(xdg.as_deref(), socket),
                started_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64),
                counts: Counts::default(),
            };
            let registration = registry.register(&entry)?;
            let _ = BOARD.set(Board {
                registry,
                entry: std::sync::Mutex::new(entry),
                registration: std::sync::Mutex::new(Some(registration)),
            });
            Ok(())
        });
    if let Err(e) = joined {
        tracing::error!(error = %e, "daemon registry unavailable; this daemon is not discoverable");
    }
}

/// This daemon's label in the registry, or the one it would have.
pub fn own_label() -> String {
    match BOARD.get() {
        Some(board) => board
            .entry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .label
            .clone(),
        None => label_for(
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .as_deref(),
            Path::new("shux.sock"),
        ),
    }
}

/// Record this daemon's counts in its entry, when they changed.
pub fn set_counts(counts: Counts) {
    let Some(board) = BOARD.get() else { return };
    let mut entry = board.entry.lock().unwrap_or_else(|e| e.into_inner());
    if entry.counts == counts {
        return;
    }
    entry.counts = counts;
    if let Err(e) = board.registry.write(&entry) {
        tracing::warn!(error = %e, "daemon registry: counts not written");
    }
}

/// Remove this daemon's entry and lock, at a clean stop.
pub fn leave() {
    let Some(board) = BOARD.get() else { return };
    let taken = board
        .registration
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(registration) = taken {
        board.registry.unregister(registration);
    }
}

fn is_our_socket(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    m.file_type().is_socket() && m.uid() == me()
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
}
