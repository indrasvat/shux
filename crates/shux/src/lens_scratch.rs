//! Scratch sessions + `lens.run` composite (lens PRD §8 SPEC-E, task 077 P5).
//!
//! Scratch sessions are created ONLY by `lens.run` (DEC-21): there is no
//! public `session.create` scratch parameter and no other way to allocate
//! one. This module owns:
//! - the scratch registry (in-memory `ScratchRegistry` + a mirrored
//!   `$XDG_RUNTIME_DIR/shux/scratch-registry.json`, LENS-R-044) so a fresh
//!   daemon can kill orphaned scratch process groups left by a prior
//!   incarnation (scratch never survives restart, DEC-7/B6). Persisted
//!   atomically (temp-file + rename); a corrupt file is preserved as
//!   `.corrupt` evidence, never silently deleted.
//! - quota accounting (LENS-R-043): `try_reserve` checks the quota and
//!   reserves a slot in ONE critical section, so concurrent `lens.run`
//!   calls can never overshoot 16 (P5 convergence round 1, codex B1).
//! - per-scratch reap timers (`post_exit_ttl_ms` / `max_runtime_ms`,
//!   LENS-R-042), event-driven off the same `pane.exited` bus event the
//!   daemon already fires (no polling — §16.1 guardrail 3). The reap has
//!   the pane's PTY task end the group SIGTERM-first (LENS-R-042), and
//!   removes the registry row only once that task confirms the group is
//!   gone (codex B3: a daemon crash mid-reap must leave the row for the
//!   next incarnation's startup reap).
//! - the `lens.run` RPC handler (LENS-R-040/041/045/046).
//! - the daemon-level lens audit log (`LensAuditLog`, LENS-R-052):
//!   sha256-chained NDJSON at `$XDG_STATE_HOME/shux/lens-audit.ndjson`,
//!   appends serialized behind a mutex with the chain head cached in
//!   memory (no chain forks under concurrency, no O(n²) file re-reads),
//!   rotated at 1 MiB (each rotated file carries its own genesis-rooted
//!   chain), with a `verify_chain` checker so tampering is detectable.
//!
//! `lens.run`'s response is `{session_id, pane_id, revision}` (+
//! `exit_code` when `wait:true`) per §8.1 — it does NOT call
//! `pane.glance`/`pane.wait_settled`/`pane.diff_since` internally. Those are
//! separate RPCs an agent chains itself (see E1, §12): `lens.run` only owns
//! allocate → exec → optional completion-wait → reap-on-a-timer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use shux_rpc::{Policy, Sensitivity};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use shux_core::bus::{EventBus, SubscriptionEvent};
use shux_core::event::EventData;
use shux_core::graph::GraphHandle;
use shux_core::model::{PaneId, SessionId};

use crate::pane_io::PaneIoState;

// ── bounds (LENS-R-040) ───────────────────────────────────────────────────

pub const SCRATCH_QUOTA: usize = 16;
const DEFAULT_COLS: u64 = 80;
const DEFAULT_ROWS: u64 = 24;
const MIN_COLS: u64 = 20;
const MAX_COLS: u64 = 500;
const MIN_ROWS: u64 = 5;
const MAX_ROWS: u64 = 200;
const DEFAULT_POST_EXIT_TTL_MS: u64 = 30_000;
const MIN_POST_EXIT_TTL_MS: u64 = 0;
const MAX_POST_EXIT_TTL_MS: u64 = 300_000;
const DEFAULT_MAX_RUNTIME_MS: u64 = 3_600_000;
const MIN_MAX_RUNTIME_MS: u64 = 1_000;
const MAX_MAX_RUNTIME_MS: u64 = 86_400_000;

// ── audit (LENS-R-052) ──────────────────────────────────────────────────

const AUDIT_ROTATE_AT_BYTES: u64 = 1024 * 1024;
const AUDIT_KEEP_ROTATIONS: usize = 5;
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Daemon-level lens audit log (LENS-R-052): append-only sha256-chained
/// NDJSON at `<state dir>/lens-audit.ndjson`.
///
/// Concurrency (P5 convergence round 1, codex M2b): every append runs under
/// one mutex with the chain head CACHED in memory (read from the file once
/// at construction) — two concurrent appends can never both chain off the
/// same `prev_hash` (a forked chain would read as a false tamper alarm),
/// and appends stop re-reading the whole file per entry (O(n²)).
///
/// Rotation: mirrors the per-plugin audit log — at 1 MiB the current file
/// rotates to `.1` (existing `.N` shift up; `.5` is discarded). The hash
/// chain CARRIES ACROSS files (P5 round-2 codex minor): the fresh file
/// opens with an `audit.rotate` header entry whose `prev_hash` is the
/// rotated-out file's final hash (and which names its predecessor — a
/// historical label; later rotations shift filenames, continuity is
/// verified by hash, not name). `verify_chain_set` walks the whole
/// rotation set as one chain, so deleting or reordering an interior
/// rotated file is detectable. Inherent residual: the OLDEST file's
/// predecessor is legitimately discarded (keep-5), so its first
/// `prev_hash` is a trust anchor — deleting the ENTIRE rotated set (or
/// the single oldest file) remains undetectable by construction.
///
/// Caller field: entries read `shux_rpc::current_caller()` — a
/// `tokio::task_local!` the plugin dispatch wrapper scopes to
/// `plugin:<uuid>` around each router dispatch (P5 round-1 claude N3,
/// adjudicated). UDS requests and daemon-internal tasks (reap timers,
/// startup reap) carry no scope and default to `"uds"`.
///
/// Writes are best-effort: a failure is logged, never surfaced — losing an
/// audit line must not break the scratch lifecycle it documents (same
/// posture as the per-plugin audit log).
pub struct LensAuditLog {
    path: PathBuf,
    /// Chain head of the CURRENT file. Guards the whole read-modify-append
    /// (rotate-check + hash + write) so appends serialize.
    last_hash: StdMutex<String>,
}

impl LensAuditLog {
    /// Open (or start) the audit log inside `state_dir` (the caller
    /// resolves `$XDG_STATE_HOME/shux`). Reads the existing file's last
    /// line ONCE to seed the chain-head cache.
    pub fn open(state_dir: &Path) -> Arc<Self> {
        let path = state_dir.join("lens-audit.ndjson");
        let last = last_hash_in_file(&path).unwrap_or_else(|| GENESIS_HASH.to_string());
        Arc::new(Self {
            path,
            last_hash: StdMutex::new(last),
        })
    }

    /// Open at the default daemon location (`$XDG_STATE_HOME/shux`).
    pub fn open_default() -> Arc<Self> {
        Self::open(&xdg_state_home())
    }

    /// Append one chained NDJSON line, on the blocking pool: the write
    /// serializes on a lock and does file I/O, and one stalled writer must not
    /// park the async workers every RPC is served on. Returns once written.
    pub async fn append(self: &Arc<Self>, entry: serde_json::Value) {
        let log = self.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || log.append_blocking(entry)).await {
            tracing::warn!(error = %e, "lens-audit: the append task failed");
        }
    }

    /// [`Self::append`] for a caller already off the async workers. `entry`
    /// must be a JSON object and must NOT set `prev_hash`/`hash` — both are
    /// computed here, under the serializing lock.
    pub fn append_blocking(&self, entry: serde_json::Value) {
        let mut last = match self.last_hash.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        // Rotate BEFORE the write, under the same lock. The chain head is
        // NOT reset (P5 round-2 codex minor: independent per-file genesis
        // chains made deleting/reordering a whole rotated file
        // undetectable) — the fresh file's first entry is a rotation
        // header that chains directly off the rotated-out file's final
        // hash and names its predecessor, so `verify_chain_set` can walk
        // the whole rotation set as ONE chain.
        if let Ok(meta) = std::fs::metadata(&self.path)
            && meta.len() > AUDIT_ROTATE_AT_BYTES
        {
            if let Err(e) = rotate_audit(&self.path) {
                tracing::warn!(error = %e, "lens-audit: rotation failed; appending to the oversized file");
            } else {
                let predecessor = self
                    .path
                    .with_extension("ndjson.1")
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "lens-audit.ndjson.1".to_string());
                self.append_locked(
                    &mut last,
                    json!({
                        "ts": iso_now(),
                        "method": "audit.rotate",
                        "predecessor": predecessor,
                    }),
                );
            }
        }

        self.append_locked(&mut last, entry);
    }

    /// The chained write itself, under the caller-held head lock: stamp
    /// `prev_hash` from the cached head, hash, append, advance the head.
    fn append_locked(&self, last: &mut String, mut entry: serde_json::Value) {
        let prev_hash = last.clone();
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("prev_hash".into(), json!(prev_hash));
        }
        let canonical = serde_json::to_vec(&entry).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(prev_hash.as_bytes());
        hasher.update(&canonical);
        let hash = hex_encode(&hasher.finalize());
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("hash".into(), json!(hash.clone()));
        }

        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut line = match serde_json::to_vec(&entry) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "lens-audit: serialize failed");
                return;
            }
        };
        line.push(b'\n');
        use std::io::Write;
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&line) {
                    tracing::warn!(error = %e, path = %self.path.display(), "lens-audit: write failed");
                    return;
                }
                *last = hash;
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %self.path.display(), "lens-audit: open failed");
            }
        }
    }
}

/// Shift `lens-audit.ndjson.{N}` → `.{N+1}` for N in 4..=1, then rotate the
/// live file to `.1`. Discards the oldest (`.5`). Same scheme as the
/// per-plugin audit log.
fn rotate_audit(path: &Path) -> std::io::Result<()> {
    for n in (1..AUDIT_KEEP_ROTATIONS).rev() {
        let from = path.with_extension(format!("ndjson.{n}"));
        let to = path.with_extension(format!("ndjson.{}", n + 1));
        if from.exists() {
            let _ = std::fs::rename(&from, &to);
        }
    }
    std::fs::rename(path, path.with_extension("ndjson.1"))
}

fn last_hash_in_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let last_line = text.lines().next_back()?;
    let v: serde_json::Value = serde_json::from_str(last_line).ok()?;
    v.get("hash").and_then(|h| h.as_str()).map(str::to_string)
}

/// Anchor requirement for the first entry of an audit file under
/// verification (P5 round-3 codex minor: a freely-adopted first
/// `prev_hash` made deleting a PREFIX of lines undetectable — the anchor
/// must be externally justified, never self-declared).
#[derive(Clone, Copy)]
enum ChainAnchor<'a> {
    /// The first entry's `prev_hash` must equal this exact hash (the zero
    /// genesis, or the verified final hash of the predecessor file
    /// supplied by the set walker).
    Exact(&'a str),
    /// The predecessor was LEGITIMATELY discarded (keep-5 rotation): the
    /// first entry must still justify its anchor structurally — either
    /// the zero genesis (true first file) or an `audit.rotate`
    /// continuation header (whose stored prev is then adopted). A plain
    /// entry with an arbitrary prev is rejected: that is exactly what a
    /// prefix deletion leaves behind.
    TrustedStart,
}

/// Verify one audit file's internal hash chain (P5 convergence round 1,
/// codex M2d: a write-only chain is decoration — nothing could detect
/// tampering). Returns `(entries_verified, final_hash)` — `final_hash` is
/// the anchor itself for an empty file (only meaningful under `Exact`).
/// Fails on: a non-JSON line, an unjustified first anchor (see
/// [`ChainAnchor`]), a `prev_hash` that does not match the running head,
/// or a stored `hash` that does not match the recomputation over
/// `sha256(prev_hash ‖ canonical(entry sans `hash`))`.
fn verify_chain_file(path: &Path, anchor: ChainAnchor<'_>) -> Result<(usize, String), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut prev: Option<String> = match anchor {
        ChainAnchor::Exact(h) => Some(h.to_string()),
        ChainAnchor::TrustedStart => None,
    };
    let mut count = 0usize;
    for (i, line) in text.lines().enumerate() {
        let mut v: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("line {}: not JSON: {e}", i + 1))?;
        let stored_prev = v
            .get("prev_hash")
            .and_then(|h| h.as_str())
            .ok_or_else(|| format!("line {}: missing prev_hash", i + 1))?
            .to_string();
        let expected = match &prev {
            Some(h) => h.clone(),
            None => {
                // TrustedStart, first entry: the anchor must be
                // structurally justified — genesis, or a rotation
                // continuation header (codex round-3: never adopt an
                // arbitrary prev; a prefix deletion leaves exactly that).
                let is_rotate_header =
                    v.get("method").and_then(|m| m.as_str()) == Some("audit.rotate");
                if stored_prev != GENESIS_HASH && !is_rotate_header {
                    return Err(format!(
                        "line 1: unjustified chain anchor — first entry is neither \
                         genesis-rooted nor an audit.rotate continuation \
                         (prefix deletion?): prev_hash {stored_prev}"
                    ));
                }
                stored_prev.clone()
            }
        };
        if stored_prev != expected {
            return Err(format!(
                "line {}: chain break — prev_hash {} != expected {}",
                i + 1,
                stored_prev,
                expected
            ));
        }
        let stored_hash = v
            .get("hash")
            .and_then(|h| h.as_str())
            .ok_or_else(|| format!("line {}: missing hash", i + 1))?
            .to_string();
        // Recompute over the entry WITHOUT its `hash` field — exactly what
        // `append` hashed. The canonical bytes are reproducible because
        // this workspace does NOT enable serde_json's `preserve_order`
        // feature (default BTreeMap backing ⇒ sorted keys) — enabling it
        // would change the serialization order and break reverification
        // of every existing chain (PR #92 greptile P2: this is a feature
        // dependency, not an intrinsic serde_json property).
        if let Some(obj) = v.as_object_mut() {
            obj.remove("hash");
        }
        let canonical = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        hasher.update(expected.as_bytes());
        hasher.update(&canonical);
        let recomputed = hex_encode(&hasher.finalize());
        if recomputed != stored_hash {
            return Err(format!(
                "line {}: hash mismatch — stored {stored_hash}, recomputed {recomputed}",
                i + 1
            ));
        }
        prev = Some(stored_hash);
        count += 1;
    }
    Ok((count, prev.unwrap_or_else(|| GENESIS_HASH.to_string())))
}

/// True when `path` names a ROTATED audit file (`….ndjson.N`). Direct
/// verification of a rotated file is rejected (P5 round-4 codex minor):
/// `verify_chain`'s rotate-header delegation and `verify_chain_set`'s
/// sibling resolution both derive the rotation set from the LIVE path via
/// `with_extension("ndjson.N")` — handed `lens-audit.ndjson.1` directly,
/// they would resolve the wrong set (`….ndjson.1.N`) and TrustedStart
/// would accept the header without a verified predecessor.
fn is_rotated_audit_path(path: &Path) -> bool {
    let numeric_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()));
    numeric_ext
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with(".ndjson"))
}

/// Verify a standalone audit file with a STRICT external anchor (P5
/// round-3 codex minor): genesis-rooted files verify directly; a file
/// opening with an `audit.rotate` continuation header delegates to the
/// full [`verify_chain_set`] walk (the anchor is only justified by its
/// verified predecessor); anything else — e.g. the remains of a prefix
/// deletion — is rejected. Rotated files (`….ndjson.N`) must be verified
/// through `verify_chain_set` on the LIVE path (P5 round-4 codex minor —
/// a direct rotated-file argument would resolve the wrong sibling set and
/// self-justify its continuation header).
///
/// Consumed by the unit + black-box test suites today; the natural future
/// surface is a `shux lens audit verify` CLI verb — P6 CLI-polish material.
pub fn verify_chain(path: &Path) -> Result<usize, String> {
    if is_rotated_audit_path(path) {
        return Err(format!(
            "{} is a rotated audit file: verify it via verify_chain_set on \
             the live log path (a direct rotated-file verification would \
             resolve the wrong sibling set and cannot justify its \
             continuation anchor)",
            path.display()
        ));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let Some(first_line) = text.lines().next() else {
        return Ok(0); // empty log — nothing to verify
    };
    let first: serde_json::Value =
        serde_json::from_str(first_line).map_err(|e| format!("line 1: not JSON: {e}"))?;
    let first_prev = first.get("prev_hash").and_then(|h| h.as_str());
    if first_prev == Some(GENESIS_HASH) {
        return verify_chain_file(path, ChainAnchor::Exact(GENESIS_HASH)).map(|(n, _)| n);
    }
    if first.get("method").and_then(|m| m.as_str()) == Some("audit.rotate") {
        // Continuation: only the set walk can justify the anchor.
        return verify_chain_set(path);
    }
    Err(format!(
        "line 1: unjustified chain anchor — first entry is neither genesis-rooted \
         nor an audit.rotate continuation (prefix deletion?): prev_hash {:?}",
        first_prev.unwrap_or("<missing>")
    ))
}

/// Verify the WHOLE rotation set as one chain (P5 round-2 codex minor):
/// oldest present rotated file (`.5` … `.1`) through the live file, each
/// subsequent file required to chain exactly off its predecessor's final
/// hash — so deleting or reordering an interior rotated file breaks
/// verification. The oldest present file's anchor must still be
/// structurally justified (genesis or an `audit.rotate` continuation
/// header — its predecessor was legitimately discarded by keep-5), so a
/// prefix deletion inside the oldest file is caught too.
/// Returns the total number of verified entries across the set.
pub fn verify_chain_set(live_path: &Path) -> Result<usize, String> {
    if is_rotated_audit_path(live_path) {
        return Err(format!(
            "{} is a rotated audit file, not the live log: the rotation set \
             must be resolved from the live path",
            live_path.display()
        ));
    }
    let mut files: Vec<PathBuf> = (1..=AUDIT_KEEP_ROTATIONS)
        .map(|n| live_path.with_extension(format!("ndjson.{n}")))
        .filter(|p| p.exists())
        .collect();
    files.reverse(); // .5 (oldest) first … .1 last
    files.push(live_path.to_path_buf());

    let mut anchor: Option<String> = None;
    let mut total = 0usize;
    for f in &files {
        let file_anchor = match &anchor {
            Some(h) => ChainAnchor::Exact(h),
            None => ChainAnchor::TrustedStart,
        };
        let (n, final_hash) =
            verify_chain_file(f, file_anchor).map_err(|e| format!("{}: {e}", f.display()))?;
        anchor = Some(final_hash);
        total += n;
    }
    Ok(total)
}

fn xdg_state_home() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("shux");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("shux");
    }
    PathBuf::from("shux-state")
}

pub(crate) fn iso_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Exact decoded byte length of a standard (padded) base64 string —
/// `len/4*3` minus the trailing `=` padding (P5 round-2 claude nit: the
/// unpadded formula over-reported `bytes_returned` by up to 2).
pub(crate) fn b64_decoded_len(b64: &str) -> usize {
    let pad = b64.bytes().rev().take_while(|&b| b == b'=').count();
    (b64.len() / 4 * 3).saturating_sub(pad)
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Move a corrupt registry aside as `<path>.corrupt.<unix_ms>`, adding
/// `.<n>` when that name is taken. Linking first never replaces an
/// existing file, as a rename would.
fn preserve_corrupt_registry(path: &Path, now: SystemTime) -> std::io::Result<PathBuf> {
    preserve_corrupt_registry_with(path, now, |from, to| std::fs::hard_link(from, to))
}

fn preserve_corrupt_registry_with(
    path: &Path,
    now: SystemTime,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    use std::io::ErrorKind;
    let stamp = unix_ms(now);
    let mut n = 0u64;
    loop {
        let corrupt = match n {
            0 => path.with_extension(format!("json.corrupt.{stamp}")),
            n => path.with_extension(format!("json.corrupt.{stamp}.{n}")),
        };
        match link(path, &corrupt) {
            Ok(()) => {
                if let Err(e) = std::fs::remove_file(path)
                    && e.kind() != ErrorKind::NotFound
                {
                    tracing::warn!(error = %e, "scratch-registry: corrupt original not removed");
                }
                return Ok(corrupt);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            // No hard link here: rename onto a name seen free. The daemon's
            // instance lock makes it the only writer of these names.
            Err(_) => match std::fs::symlink_metadata(&corrupt) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    std::fs::rename(path, &corrupt)?;
                    return Ok(corrupt);
                }
                Err(e) => return Err(e),
            },
        }
        n += 1;
    }
}

// ── process start-time token (LENS-R-044 "start time matches") ──────────

/// An OS-reported process start token for `pid`, used to disambiguate a
/// recycled PID from the process the registry actually recorded (P5
/// convergence round 1, codex M4 — adjudicated IMPLEMENT). The token is
/// only ever compared against another token read the same way on the same
/// machine:
/// - macOS: `proc_pidinfo(PROC_PIDTBSDINFO)` → `pbi_start_tvsec/usec`
///   (µs-resolution wall-clock start time).
/// - Linux: `/proc/<pid>/stat` field 22 (`starttime`, clock ticks since
///   boot — stable across daemon restarts within one boot; after a real
///   reboot ticks differ and the mismatch correctly suppresses the kill).
///
/// `None` when the process is gone or the read fails.
#[cfg(target_os = "macos")]
pub(crate) fn process_start_token(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, which is
    // a properly aligned, zeroed proc_bsdinfo we own; no aliasing.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if ret != size {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_token(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm (field 2) may contain spaces/parens; fields 3.. start after the
    // LAST ')'. starttime is field 22 overall → the 20th token after state.
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn process_start_token(_pid: u32) -> Option<u64> {
    // Unsupported platform: registration stores 0 → startup reap falls
    // back to liveness-only (documented).
    None
}

// ── registry (LENS-R-043/044) ────────────────────────────────────────────

/// One live scratch session's bookkeeping. The `Serialize`/`Deserialize`
/// subset (`RegistryRow`) is what hits disk; `explicit_kill`/`claimed` are
/// in-memory control state for THIS daemon incarnation (a restarted daemon
/// has neither — it kills by pgid + start-token match). The reaper task is
/// fire-and-forget (`tokio::spawn`, never joined); cancelling
/// `explicit_kill` makes it return promptly.
struct ScratchState {
    pane_id: PaneId,
    pgid: u32,
    /// OS-reported start token of the group leader at registration
    /// (LENS-R-044 "start time matches"); 0 when capture failed.
    start_time: u64,
    created_at_unix_ms: u64,
    max_runtime_deadline_unix_ms: u64,
    /// Cancelled by `on_session_killed` (explicit `session.kill`) so the
    /// reaper task returns immediately instead of racing its own reap.
    explicit_kill: CancellationToken,
    /// Recovered from a previous daemon: no PTY task here owns its group.
    inherited: bool,
    /// What this scratch's PTY task published when it finished ending its
    /// group: `Some(true)` only if it was confirmed empty. None when inherited.
    ended: Option<tokio::sync::watch::Receiver<Option<bool>>>,
    /// Reap-ownership guard (P5 round-1 claude N6): whoever flips this via
    /// `claim()` owns the kill/audit/remove sequence; the loser backs off.
    /// Prevents a timer-reap and an explicit kill double-auditing the same
    /// scratch.
    claimed: bool,
}

/// On-disk registry row (LENS-R-044 schema + the adjudicated `start_time`
/// extension): `{session_id, pgid, start_time, created_at,
/// max_runtime_deadline}`.
#[derive(Clone, Serialize, Deserialize)]
pub struct RegistryRow {
    session_id: String,
    pgid: u32,
    #[serde(default)]
    start_time: u64,
    created_at: u64,
    max_runtime_deadline: u64,
}

struct RegistryInner {
    rows: HashMap<SessionId, ScratchState>,
    /// Slots reserved by in-flight `lens.run` calls that have passed the
    /// quota check but not yet committed a row (LENS-R-043 atomicity —
    /// P5 round-1 codex B1). `rows.len() + reserved + opaque_unresolved`
    /// is the quota-relevant total.
    reserved: usize,
    /// Recovered rows whose `session_id` does not parse (P5 round-5
    /// codex): no session-keyed reaper can be armed for them, but they
    /// represent REAL live groups whose kill stayed unconfirmed at seed
    /// time — every normal persist must carry them (the invariant: never
    /// silently lost) until the next incarnation's startup reap retries.
    opaque_unresolved: Vec<RegistryRow>,
}

/// The info a reap path needs once it has claimed a scratch (see
/// `ScratchRegistry::claim`).
struct ClaimedScratch {
    pane_id: PaneId,
    pgid: u32,
    start_time: u64,
    inherited: bool,
    ended: Option<tokio::sync::watch::Receiver<Option<bool>>>,
    explicit_kill: CancellationToken,
}

#[derive(Clone)]
pub struct ScratchRegistry {
    inner: Arc<StdMutex<RegistryInner>>,
    registry_path: PathBuf,
    audit: Arc<LensAuditLog>,
}

/// A reserved-but-uncommitted quota slot (LENS-R-043 atomic
/// check-and-reserve). Dropping it without `commit` releases the slot —
/// every failure/rollback path in `lens.run` releases by construction.
struct ScratchReservation {
    registry: ScratchRegistry,
    committed: bool,
}

impl ScratchReservation {
    /// Convert the reservation into a committed registry row. Runs the
    /// release + insert + persist in ONE critical section.
    fn commit(mut self, id: SessionId, state: ScratchState) {
        self.committed = true;
        let mut inner = self.registry.lock_inner();
        inner.reserved = inner.reserved.saturating_sub(1);
        inner.rows.insert(id, state);
        self.registry.persist(&inner);
    }
}

impl Drop for ScratchReservation {
    fn drop(&mut self) {
        if !self.committed {
            let mut inner = self.registry.lock_inner();
            inner.reserved = inner.reserved.saturating_sub(1);
        }
    }
}

impl ScratchRegistry {
    pub fn new(runtime_dir: &Path, audit: Arc<LensAuditLog>) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(RegistryInner {
                rows: HashMap::new(),
                reserved: 0,
                opaque_unresolved: Vec::new(),
            })),
            registry_path: runtime_dir.join("scratch-registry.json"),
            audit,
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Atomic quota check-and-reserve (LENS-R-043; P5 round-1 codex B1).
    /// `Err((current_total, quota))` when full. The returned reservation
    /// counts toward the quota until committed or dropped, so N concurrent
    /// `lens.run` calls racing at `quota - 1` admit exactly one.
    fn try_reserve(&self) -> Result<ScratchReservation, (usize, usize)> {
        let mut inner = self.lock_inner();
        let total = inner.rows.len() + inner.reserved + inner.opaque_unresolved.len();
        if total >= SCRATCH_QUOTA {
            return Err((total, SCRATCH_QUOTA));
        }
        inner.reserved += 1;
        drop(inner);
        Ok(ScratchReservation {
            registry: self.clone(),
            committed: false,
        })
    }

    /// Snapshot of every currently-registered scratch session id. Used by
    /// `session.list` to filter/annotate without holding the registry lock
    /// across the JSON-building loop.
    pub fn ids(&self) -> std::collections::HashSet<SessionId> {
        self.lock_inner().rows.keys().copied().collect()
    }

    /// Claim reap ownership of a scratch (P5 round-1 claude N6): returns
    /// the kill info exactly once — a second claimant (timer reap racing an
    /// explicit `session.kill`) gets `None` and must back off. The row
    /// STAYS in the registry (and on disk) until `remove` — a daemon crash
    /// between claim and kill leaves the row for the next incarnation's
    /// startup reap (codex B3).
    fn claim(&self, id: &SessionId) -> Option<ClaimedScratch> {
        let mut inner = self.lock_inner();
        let state = inner.rows.get_mut(id)?;
        if state.claimed {
            return None;
        }
        state.claimed = true;
        Some(ClaimedScratch {
            pane_id: state.pane_id,
            pgid: state.pgid,
            start_time: state.start_time,
            inherited: state.inherited,
            ended: state.ended.clone(),
            explicit_kill: state.explicit_kill.clone(),
        })
    }

    /// Remove a row + persist. Called only AFTER the reap sequence has
    /// confirmed the process group dead (codex B3 ordering).
    fn remove(&self, id: &SessionId) {
        let mut inner = self.lock_inner();
        inner.rows.remove(id);
        self.persist(&inner);
    }

    /// Rewrite the registry file from the in-memory rows (LENS-R-044:
    /// "persist ... on every change"). ATOMIC: writes a sibling temp file
    /// and renames it over the target (P5 round-1 codex B2 — a crash
    /// mid-`std::fs::write` truncate left partial JSON that the next
    /// startup could not act on). Small sync I/O under the registry lock —
    /// ≤ `SCRATCH_QUOTA` rows, same tradeoff as the plugin audit log.
    fn persist(&self, inner: &RegistryInner) {
        let mut rows: Vec<RegistryRow> = inner
            .rows
            .iter()
            .map(|(id, s)| RegistryRow {
                session_id: id.to_string(),
                pgid: s.pgid,
                start_time: s.start_time,
                created_at: s.created_at_unix_ms,
                max_runtime_deadline: s.max_runtime_deadline_unix_ms,
            })
            .collect();
        // Opaque unresolved rows ride along in EVERY persist (P5 round-5
        // codex — without this, the first normal persist clobbered them,
        // the same B3-class hole one branch deep).
        rows.extend(inner.opaque_unresolved.iter().cloned());
        persist_rows_atomic(&self.registry_path, &rows);
    }

    /// Startup reap (LENS-R-044/DEC-7): read a leftover registry file from
    /// a prior daemon incarnation; kill every row's process GROUP unless
    /// the leader's OS start token proves the PID was recycled; delete the
    /// file; write one audit entry per row. Runs BEFORE the RPC server
    /// accepts `lens.run` calls.
    ///
    /// Decision table (codex M4 + P5 round-2 codex N2):
    /// - recorded token 0 (capture failed at registration): liveness-only
    ///   fallback — the kill sequence's own group probe decides (logged).
    /// - leader alive, token MATCHES: ours — kill.
    /// - leader alive, token DIFFERS: recycled PID — spare (row still
    ///   cleared with the file).
    /// - leader GONE (`process_start_token` None): the group may still
    ///   hold our descendants (`sh -c 'sleep 999 & exit'` leaves the sleep
    ///   in the group after the leader exits) — a pgid stays allocated,
    ///   and cannot be recycled as a new process's PID, while ANY member
    ///   lives, so a live group with a dead leader is OURS: kill it (the
    ///   sequence's killpg(pgid, 0) probe is the liveness check). Residual
    ///   edge: the whole group died AND the pgid was recycled by an
    ///   unrelated NEW group inside the restart window — same class as
    ///   the §17 M14 double-fork tolerance, documented in the task file.
    ///
    /// Corrupt file (codex B2): preserved as `<path>.corrupt.<unix_ms>[.<n>]`
    /// (timestamped so repeated corrupt startups never overwrite earlier
    /// evidence — P5 round-2 codex minor), logged at ERROR, never silently
    /// deleted; nothing is killed.
    ///
    /// Per-row resolution (P5 round-3 codex — N3 at the startup path):
    /// rows resolve INDIVIDUALLY. Died/AlreadyDead rows are audited and
    /// dropped; an UNCONFIRMED row gets an ERROR log, NO reap audit, and
    /// is RE-PERSISTED (atomic persist of the surviving subset) so the
    /// next restart retries it — the file is deleted only when every row
    /// resolved. Unconditional deletion here was the B3-class hole moved
    /// to startup: a stubborn group surviving this reap became invisible
    /// to every future restart.
    ///
    /// Returns `(killed, unresolved)` (P5 round-4 codex): the caller MUST
    /// seed its live registry with the unresolved rows via
    /// [`ScratchRegistry::seed_unresolved`] — otherwise the daemon's very
    /// first normal persist (which rewrites the file from in-memory rows)
    /// would clobber them before the next restart could retry.
    pub async fn startup_reap(
        runtime_dir: &Path,
        audit: &Arc<LensAuditLog>,
    ) -> (usize, Vec<RegistryRow>) {
        let path = runtime_dir.join("scratch-registry.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return (0, Vec::new());
        };
        let rows: Vec<RegistryRow> = match serde_json::from_str(&text) {
            Ok(r) => r,
            Err(e) => {
                match preserve_corrupt_registry(&path, SystemTime::now()) {
                    Ok(corrupt) => tracing::error!(
                        error = %e,
                        preserved = %corrupt.display(),
                        "scratch-registry: unreadable (crash mid-write or tampering); \
                         preserving as evidence — NOT killing anything; inspect + remove manually"
                    ),
                    Err(re) => tracing::error!(
                        error = %e,
                        preserve_error = %re,
                        "scratch-registry: unreadable, and could not preserve the corrupt file"
                    ),
                }
                return (0, Vec::new());
            }
        };
        let mut killed = 0usize;
        let mut unresolved: Vec<RegistryRow> = Vec::new();
        for row in rows {
            let outcome = kill_pgid_lens_sequence(row.pgid, row.start_time).await;
            let was_killed = match outcome {
                KillOutcome::Died => true,
                KillOutcome::AlreadyDead => false,
                KillOutcome::Unconfirmed => {
                    // Row NOT resolved: no reap audit (nothing was reaped),
                    // re-persist so the next restart retries.
                    tracing::error!(
                        pgid = row.pgid,
                        session_id = %row.session_id,
                        "scratch-registry startup reap: group death UNCONFIRMED; \
                         re-persisting the row for the next restart's reap"
                    );
                    unresolved.push(row);
                    continue;
                }
            };
            if was_killed {
                killed += 1;
            }
            audit
                .append(json!({
                    "ts": iso_now(),
                    "caller": shux_rpc::current_caller(),
                    "method": "scratch.reap",
                    "reason": "registry",
                    "session_id": row.session_id,
                    "pgid": row.pgid,
                    "killed": was_killed,
                }))
                .await;
        }
        // persist_rows_atomic removes the file when the list is empty —
        // deletion happens ONLY when every row resolved. The unresolved
        // rows also go back to the caller for live-registry seeding (P5
        // round-4 codex: without seeding, the first normal persist of the
        // fresh daemon would rewrite this file from its empty in-memory
        // rows and silently lose them).
        persist_rows_atomic(&path, &unresolved);
        (killed, unresolved)
    }

    /// Seed the LIVE registry with rows a startup reap could not resolve
    /// (P5 round-4 codex — the daemon-lifecycle half of N3): each row is
    /// inserted as a real registry row, so (a) every normal persist
    /// carries it, (b) it counts toward the quota (the group is genuinely
    /// alive), and (c) a standard reaper is armed with a short deadline so
    /// the RUNNING daemon retries the kill — row removal stays conditional
    /// on confirmed death via the existing honest-verdict machinery; a
    /// retry that is again unconfirmed leaves the row persisted for the
    /// next restart. The seeded pane id is a fresh ghost (the pane/session
    /// died with the previous daemon); pane teardown and graph destroy are
    /// no-ops for it by construction.
    ///
    /// A row whose `session_id` does not parse (P5 round-5 codex — the
    /// last clobber branch) cannot be keyed into `rows`, but the KILL only
    /// needs the pgid: it is retried inline in pass 2. Confirmed dead →
    /// audited (reason=registry, the raw string as session_id) and
    /// durably dropped (round-6); unconfirmed → it stays on the OPAQUE
    /// unresolved list that `persist` serializes alongside `rows` on every
    /// write, so the next incarnation's startup reap picks it up again.
    /// Never silently lost.
    ///
    /// TWO-PASS structure (P5 round-7 codex — the multi-row clobber):
    /// PASS 1 parks EVERY row in memory FIRST (parseable → `rows`,
    /// unparseable → `opaque_unresolved`) with no kills and no persists;
    /// only then does PASS 2 process rows (inline kills for opaque,
    /// reaper arming for parseable). Sequential processing used to leave
    /// not-yet-reached rows existing ONLY on disk — an early confirmed
    /// resolution's persist rewrote the file from memory and dropped the
    /// unseeded later rows (and a crash in that window lost them
    /// entirely). With pass 1 complete, memory is a SUPERSET of the
    /// unresolved disk rows before any persist can rewrite the file.
    ///
    /// Call BEFORE the RPC server starts serving, so seeded rows are
    /// quota-visible to the very first `lens.run`.
    pub async fn seed_unresolved(
        &self,
        rows: Vec<RegistryRow>,
        graph: &GraphHandle,
        io_state: &Arc<Mutex<PaneIoState>>,
        event_bus: &EventBus,
        retry_delay: Duration,
    ) {
        // ── PASS 1: park everything in memory. No kills, no persists. ──
        let mut parseable: Vec<(SessionId, PaneId, CancellationToken)> = Vec::new();
        let mut opaque: Vec<RegistryRow> = Vec::new();
        {
            let mut inner = self.lock_inner();
            for row in rows {
                match row.session_id.parse::<SessionId>() {
                    Ok(session_id) => {
                        let explicit_kill = CancellationToken::new();
                        let ghost_pane = PaneId::new();
                        inner.rows.insert(
                            session_id,
                            ScratchState {
                                pane_id: ghost_pane,
                                pgid: row.pgid,
                                start_time: row.start_time,
                                created_at_unix_ms: row.created_at,
                                max_runtime_deadline_unix_ms: row.max_runtime_deadline,
                                inherited: true,
                                ended: None,
                                explicit_kill: explicit_kill.clone(),
                                claimed: false,
                            },
                        );
                        parseable.push((session_id, ghost_pane, explicit_kill));
                    }
                    Err(_) => {
                        tracing::error!(
                            session_id = %row.session_id,
                            pgid = row.pgid,
                            "scratch-registry seed: unparseable session id; \
                             parked opaquely — retrying the kill inline shortly \
                             (the sequence only needs the pgid)"
                        );
                        inner.opaque_unresolved.push(row.clone());
                        opaque.push(row);
                    }
                }
            }
            // No persist here: the disk file already holds exactly these
            // rows (startup_reap re-persisted them); the invariant only
            // requires memory ⊇ unresolved-disk-rows before the NEXT
            // rewrite, which now holds.
        }

        // ── PASS 2a: arm the standard reaper for every parseable row. ──
        for (session_id, ghost_pane, explicit_kill) in parseable {
            tracing::warn!(
                %session_id,
                retry_in_ms = retry_delay.as_millis() as u64,
                "scratch-registry seed: unresolved row from the previous \
                 daemon; retrying its reap shortly"
            );
            // Standard reaper, short deadline, honest audit reason: the
            // deadline arm fires (no pane-exit event can ever match the
            // ghost pane) and the reap retries through kill_confirmed; its
            // confirmed resolution goes through `registry.remove`, which
            // persists as part of itself.
            tokio::spawn(scratch_reaper(
                session_id,
                ghost_pane,
                event_bus.subscribe_filtered(vec!["pane.exited".to_string()]),
                Instant::now() + retry_delay,
                0,
                graph.clone(),
                io_state.clone(),
                self.clone(),
                explicit_kill,
                "registry",
            ));
        }

        // ── PASS 2b: resolve the opaque rows inline. ──
        for row in opaque {
            let outcome = kill_with_retry(row.pgid, row.start_time).await;
            if outcome == KillOutcome::Unconfirmed {
                tracing::error!(
                    session_id = %row.session_id,
                    pgid = row.pgid,
                    "scratch-registry seed: inline kill UNCONFIRMED; carrying \
                     the row opaquely through every persist for the next restart"
                );
                // Already parked on `opaque_unresolved` in pass 1 — every
                // persist carries it from here on.
                continue;
            }
            // Resolved: audited with the RAW id string, then durably
            // dropped (P5 round-6 codex — startup_reap re-persisted this
            // row to disk, so without an immediate persist a restart in
            // the window would reprocess it and duplicate the audit).
            self.audit
                .append(json!({
                    "ts": iso_now(),
                    "caller": shux_rpc::current_caller(),
                    "method": "scratch.reap",
                    "reason": "registry",
                    "session_id": row.session_id,
                    "pgid": row.pgid,
                    "killed": outcome == KillOutcome::Died,
                }))
                .await;
            let mut inner = self.lock_inner();
            inner
                .opaque_unresolved
                .retain(|r| !(r.session_id == row.session_id && r.pgid == row.pgid));
            // INVARIANT (P5 round-7 codex): pass 1 parked EVERY row from
            // the startup vector in memory before any pass-2 persist could
            // run, so this rewrite reflects ALL still-unresolved siblings
            // — memory ⊇ unresolved disk rows, always.
            self.persist(&inner);
        }
    }
}

/// Atomically write `rows` to `path` (temp-file + rename; P5 round-1 codex
/// B2). An EMPTY list removes the file instead — "no registry" and
/// "registry with zero rows" are the same state to the startup reap.
/// Shared by `ScratchRegistry::persist` (in-memory rows) and
/// `startup_reap`'s unresolved-row re-persist (P5 round-3 codex).
fn persist_rows_atomic(path: &Path, rows: &[RegistryRow]) {
    if rows.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    let json = match serde_json::to_vec_pretty(rows) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(error = %e, "scratch-registry: serialize failed");
            return;
        }
    };
    if let Err(e) = std::fs::write(&tmp, &json) {
        tracing::warn!(error = %e, path = %tmp.display(), "scratch-registry: temp write failed");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        tracing::warn!(error = %e, path = %path.display(), "scratch-registry: rename failed");
    }
}

/// Outcome of the LENS-R-042 kill sequence — an HONEST tri-state (P5
/// round-2 codex N3: the old bool reported "killed" even when the
/// post-SIGKILL confirmation loop timed out with the group still
/// signalable, and callers then removed the registry row — resurrecting
/// the B3 orphan window for stubborn/unreaped groups).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillOutcome {
    /// The group did not exist at entry (nothing to kill).
    AlreadyDead,
    /// The group existed and its death was CONFIRMED (signal-0 probe
    /// fails) within the bounded sequence.
    Died,
    /// The group existed and still answered the probe after SIGKILL +
    /// the confirmation window. Callers MUST NOT treat the scratch as
    /// reaped — in particular the registry row must survive so the next
    /// daemon's startup reap can finish the job.
    Unconfirmed,
}

/// Test hook (P5 round-2 codex N3 — injectable confirmation): when set,
/// `kill_pgid_lens_sequence` short-circuits to `Unconfirmed` WITHOUT
/// sending any signal, simulating a group that survives SIGKILL
/// unreaped. nextest runs one process per test, so the static cannot
/// leak across tests.
#[cfg(test)]
pub(crate) static TEST_FORCE_UNCONFIRMED_KILL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Per-pgid variant of the force hook (P5 round-7 multi-row test): forces
/// `Unconfirmed` only for the matching pgid, so one row in a batch can
/// stay stubborn while its siblings confirm normally.
#[cfg(test)]
pub(crate) static TEST_FORCE_UNCONFIRMED_PGID: StdMutex<Option<u32>> = StdMutex::new(None);

/// Whether `pgid` still names the scratch's group. While any member lives
/// the kernel keeps the id from being reissued, so a process holding the
/// leader's pid with a different start token proves the group is gone and
/// the id belongs to someone else. No process on the pid: liveness alone
/// decides.
fn group_is_ours(pgid: u32, start_time: u64) -> bool {
    match (start_time, process_start_token(pgid)) {
        (_, None) => true,
        (recorded, Some(current)) => {
            let ours = recorded == current;
            if !ours {
                tracing::info!(
                    pgid,
                    "scratch reap: pgid now names another process (start token mismatch); not signalling"
                );
            }
            ours
        }
    }
}

/// The LENS-R-042 kill sequence: probe → killpg(SIGTERM) → 500 ms grace
/// (polling for group death — the only "wait for a process group to die"
/// primitive Unix offers a non-parent; deadline-bounded, never a sync-on-
/// output sleep) → killpg(SIGKILL) → bounded death confirmation.
///
/// pgid 0 is REJECTED (P5 round-1 claude N5): `killpg(0, sig)` signals the
/// CALLER's own process group — a persisted 0 would kill the daemon.
/// (Reported as `AlreadyDead`: there is nothing this caller may kill.)
///
/// Zombie caveat: a dead-but-unreaped group "exists" to the signal-0
/// probe (as `Alive` or, on macOS zombie-only groups, `Denied`) until the
/// parent — the pane PTY task in the daemon — reaps it. The daemon's
/// parent reap normally lands within the bounded loops, at which point
/// the probe flips to `Gone`; if it never lands, the outcome is honestly
/// `Unconfirmed` and the registry row survives for the next startup reap.
pub(crate) async fn kill_pgid_lens_sequence(pgid: u32, start_time: u64) -> KillOutcome {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    #[cfg(test)]
    if TEST_FORCE_UNCONFIRMED_KILL.load(std::sync::atomic::Ordering::SeqCst) {
        return KillOutcome::Unconfirmed;
    }
    #[cfg(test)]
    if TEST_FORCE_UNCONFIRMED_PGID
        .lock()
        .map(|g| *g == Some(pgid))
        .unwrap_or(false)
    {
        return KillOutcome::Unconfirmed;
    }
    if pgid == 0 {
        tracing::warn!("scratch reap: refusing pgid 0 (would signal our own group)");
        return KillOutcome::AlreadyDead;
    }
    let pid = Pid::from_raw(pgid as i32);
    match probe_group(pgid) {
        GroupProbe::Gone => return KillOutcome::AlreadyDead,
        GroupProbe::Denied => {
            // PR #92 greptile P2: a denied probe means the group EXISTS
            // (EPERM) — reporting AlreadyDead would clear the registry
            // row and silently orphan it. Denied is ambiguous, though: a
            // foreign group we may never signal, OR our own just-died
            // zombie whose parent reap is in flight (macOS probes
            // zombie-only groups as EPERM). Proceed through the bounded
            // sequence: the reap flips a transient zombie to Gone; a
            // genuinely foreign group stays Denied and falls out as
            // Unconfirmed — the row survives either way it should.
            tracing::warn!(
                pgid,
                "scratch reap: group probe denied (exists, possibly not                  ours); continuing the bounded sequence"
            );
        }
        GroupProbe::Alive => {}
    }
    // A live group nothing proves is ours: never signal it, never drop it.
    if start_time == 0 {
        tracing::warn!(
            pgid,
            "scratch reap: no start token recorded; leaving the row"
        );
        return KillOutcome::Unconfirmed;
    }
    if !group_is_ours(pgid, start_time) {
        return KillOutcome::AlreadyDead;
    }
    let _ = killpg(pid, Signal::SIGTERM);
    let grace_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < grace_deadline {
        // Only Gone concludes inside the loops; Denied keeps polling —
        // the transient zombie-EPERM window resolves when the parent
        // reap lands, and the deadline delivers the honest Unconfirmed
        // for anything that never flips.
        if probe_group(pgid) == GroupProbe::Gone {
            return KillOutcome::Died;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "re-probes the group through SIGTERM's grace period"
        )]
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if !group_is_ours(pgid, start_time) {
        return KillOutcome::Died;
    }
    let _ = killpg(pid, Signal::SIGKILL);
    let confirm_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < confirm_deadline {
        if probe_group(pgid) == GroupProbe::Gone {
            return KillOutcome::Died;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "re-probes the group until SIGKILL's death is confirmed or the window ends"
        )]
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    KillOutcome::Unconfirmed
}

/// Errno-aware signal-0 group probe (PR #92 greptile P2): the old
/// `is_err() == dead` collapse treated EPERM — "the group exists, you may
/// not signal it" — as AlreadyDead, which cleared registry rows for
/// still-live groups. Only ESRCH proves absence; every other error is
/// `Denied` and maps to Unconfirmed at the call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupProbe {
    Alive,
    Gone,
    Denied,
}

fn probe_group(pgid: u32) -> GroupProbe {
    use nix::errno::Errno;
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;
    #[cfg(test)]
    if TEST_FORCE_PROBE_DENIED
        .lock()
        .map(|g| *g == Some(pgid))
        .unwrap_or(false)
    {
        return GroupProbe::Denied;
    }
    match killpg(Pid::from_raw(pgid as i32), None) {
        Ok(()) => GroupProbe::Alive,
        Err(Errno::ESRCH) => GroupProbe::Gone,
        Err(_) => GroupProbe::Denied,
    }
}

/// Injected-probe hook for the EPERM path (PR #92 greptile P2): a real
/// permission-denied group would need a foreign-user process — not
/// something a test should spawn. When set, `probe_group` reports the
/// matching pgid as `Denied` before touching the real syscall.
#[cfg(test)]
pub(crate) static TEST_FORCE_PROBE_DENIED: StdMutex<Option<u32>> = StdMutex::new(None);

/// The kill sequence with one bounded retry of the full sequence on an
/// unconfirmed first pass (P5 round-2 codex N3's optional retry — covers
/// the transient case where a zombie leader's reap lands just past the
/// first confirmation window). Returns the FINAL outcome.
async fn kill_with_retry(pgid: u32, start_time: u64) -> KillOutcome {
    let first = kill_pgid_lens_sequence(pgid, start_time).await;
    if first != KillOutcome::Unconfirmed {
        return first;
    }
    tracing::warn!(
        pgid,
        "scratch reap: group survived the kill sequence unconfirmed; retrying once"
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "backoff before the one retry, for a zombie leader's reap to land"
    )]
    tokio::time::sleep(Duration::from_millis(500)).await;
    kill_pgid_lens_sequence(pgid, start_time).await
}

/// Kill the group and require CONFIRMED death (retry included). `false`
/// means the caller must leave the registry row in place for the next
/// daemon's startup reap.
async fn kill_confirmed(pgid: u32, start_time: u64) -> bool {
    matches!(
        kill_with_retry(pgid, start_time).await,
        KillOutcome::AlreadyDead | KillOutcome::Died
    )
}

// ── param parsing (LENS-R-040/046) ──────────────────────────────────────

#[derive(Debug)]
struct LensRunParams {
    argv: Vec<String>,
    cols: u16,
    rows: u16,
    env: Vec<(String, String)>,
    /// Deny-by-default env inheritance (task 081 D4): the gate runner sets it so the
    /// child sees ONLY the deterministic plan. Default false = prior behaviour.
    env_clear: bool,
    cwd: Option<PathBuf>,
    post_exit_ttl_ms: u32,
    max_runtime_ms: u32,
    wait: bool,
    /// Optional asciinema `.cast` path (task 083): when set, a cast recorder is armed AT SPAWN so
    /// the child's first bytes (alt-screen setup, initial geometry, early output) are captured.
    /// The gate points this at a gitignored `.shux/out/` path; never a golden.
    cast: Option<PathBuf>,
}

/// Strict ranged u64 param: absent → default; present-but-not-a-u64 →
/// INVALID_PARAMS (never a silent default — the P3 strict-typing rule);
/// out of `[min, max]` → INVALID_PARAMS. Validation happens on the FULL
/// u64 BEFORE any narrowing cast (P5 convergence round 1, codex M3:
/// `{"cols": 66000}` used to wrap through `as u16` into a legal 464, and
/// `{"post_exit_ttl_ms": 4294967297}` wrapped through `as u32` into 1).
fn ranged_u64_param(
    params: &serde_json::Value,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, shux_rpc::RpcError> {
    match params.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                shux_rpc::RpcError::invalid_params(&format!(
                    "'{key}' must be a non-negative integer"
                ))
            })?;
            if !(min..=max).contains(&n) {
                return Err(shux_rpc::RpcError::invalid_params(&format!(
                    "'{key}' {n} out of range [{min}, {max}]"
                )));
            }
            Ok(n)
        }
    }
}

fn parse_lens_run_params(params: &serde_json::Value) -> Result<LensRunParams, shux_rpc::RpcError> {
    // STRICT argv typing (PR #92 codex P2 + greptile P1): a filter_map here
    // silently dropped non-string elements — {"argv":["sh",null,"-c","cmd"]}
    // spawned a DIFFERENT command than requested. Every element must be a
    // string; anything else is INVALID_PARAMS, never a mutated command
    // (the same strict-typing rule ranged_u64_param documents).
    let argv: Vec<String> = match params.get("argv") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                match v.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "'argv' elements must all be strings",
                        ));
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(shux_rpc::RpcError::invalid_params(
                "'argv' must be an array of strings",
            ));
        }
    };
    if argv.is_empty() {
        return Err(shux_rpc::RpcError::invalid_params(
            "'argv' is required and must be a non-empty array of strings",
        ));
    }

    // Range-checked as u64 FIRST; the casts below are provably lossless
    // (max bounds fit the target types).
    let cols = ranged_u64_param(params, "cols", DEFAULT_COLS, MIN_COLS, MAX_COLS)? as u16;
    let rows = ranged_u64_param(params, "rows", DEFAULT_ROWS, MIN_ROWS, MAX_ROWS)? as u16;
    let post_exit_ttl_ms = ranged_u64_param(
        params,
        "post_exit_ttl_ms",
        DEFAULT_POST_EXIT_TTL_MS,
        MIN_POST_EXIT_TTL_MS,
        MAX_POST_EXIT_TTL_MS,
    )? as u32;
    let max_runtime_ms = ranged_u64_param(
        params,
        "max_runtime_ms",
        DEFAULT_MAX_RUNTIME_MS,
        MIN_MAX_RUNTIME_MS,
        MAX_MAX_RUNTIME_MS,
    )? as u32;

    // STRICT env typing (same finding): non-string values were silently
    // dropped, mutating the requested environment.
    let env: Vec<(String, String)> = match params.get("env") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Object(obj)) => {
            let mut out = Vec::with_capacity(obj.len());
            for (k, v) in obj {
                match v.as_str() {
                    Some(s) => out.push((k.clone(), s.to_string())),
                    None => {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "'env' values must all be strings",
                        ));
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(shux_rpc::RpcError::invalid_params(
                "'env' must be an object with string values",
            ));
        }
    };

    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);

    let wait = params
        .get("wait")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Strict, like `argv`/`cast`: a present-but-non-boolean value is a usage error, not a
    // silent `false`. `{"env_clear": "true"}` used to disable the deny-by-default
    // environment while the caller believed it was on, so the child inherited the host env
    // and a gate run lost its determinism guarantee without saying so (codex review, PR #95).
    let env_clear = match params.get("env_clear") {
        None | Some(serde_json::Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            shux_rpc::RpcError::invalid_params("'env_clear' must be a boolean (true/false)")
        })?,
    };

    // Optional cast path (task 083). Strict: present-but-not-a-non-empty-string → INVALID_PARAMS.
    let cast = match params.get("cast") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                shux_rpc::RpcError::invalid_params("'cast' must be a filesystem path string")
            })?;
            if s.trim().is_empty() {
                return Err(shux_rpc::RpcError::invalid_params(
                    "'cast' path must not be empty",
                ));
            }
            Some(PathBuf::from(s))
        }
    };

    Ok(LensRunParams {
        argv,
        cols,
        rows,
        env,
        env_clear,
        cwd,
        post_exit_ttl_ms,
        max_runtime_ms,
        wait,
        cast,
    })
}

// ── reap loop (LENS-R-042) ──────────────────────────────────────────────

/// Wait for the next `pane.exited` event matching `pane_id`. Event-driven
/// (§16.1 guardrail 3 — no polling): the caller MUST have subscribed before
/// the pane's PTY was spawned so the event can't be published-and-missed
/// before this task starts listening. After a gap the graph says whether it
/// exited; a pane absent from the graph keeps the wait going, so a ghost
/// pane's reap stays on its deadline.
async fn wait_for_pane_exit(
    mut sub: shux_core::bus::Subscription,
    pane_id: PaneId,
    graph: &GraphHandle,
) {
    loop {
        match sub.recv().await {
            Some(SubscriptionEvent::Event(ev)) => {
                if matches!(ev.data, EventData::PaneExited { pane_id: pid, .. } if pid == pane_id) {
                    return;
                }
            }
            Some(SubscriptionEvent::Lagged(_)) => {
                let snap = graph.snapshot();
                if snap
                    .panes
                    .get(&pane_id)
                    .is_some_and(|p| p.exit_status.is_some())
                {
                    return;
                }
            }
            None => return,
        }
    }
}

/// Reap a claimed scratch session: end its group, remove the session, audit.
/// A live scratch is ended by its PTY task, SIGTERM-first (LENS-R-042); one
/// inherited from a previous daemon by the startup sequence. The registry
/// row is NOT touched here — the caller removes it only after this returns
/// `true` (codex B3: the row must survive any crash window so the next
/// daemon's startup reap can finish the job).
///
/// Returns `false` when the group's end could NOT be confirmed (P5 round-2
/// codex N3): the row stays persisted, so the next daemon's startup reap
/// owns the retry.
///
/// `reason` is one of exit|max_runtime|explicit (audited; R1/R4/R7 assert
/// on it).
async fn reap_scratch(
    claim: &ClaimedScratch,
    session_id: SessionId,
    graph: &GraphHandle,
    io_state: &Arc<Mutex<PaneIoState>>,
    audit: &Arc<LensAuditLog>,
    reason: &str,
) -> bool {
    if claim.inherited {
        // No PTY task here holds the group: the startup sequence, by pgid
        // and start token, is the only way to end it.
        if !kill_confirmed(claim.pgid, claim.start_time).await {
            tracing::error!(
                pgid = claim.pgid,
                session_id = %session_id,
                "scratch reap: inherited group's death UNCONFIRMED after retry; \
                 leaving the registry row for the next daemon's startup reap"
            );
            return false;
        }
        let _ = graph.destroy_session(session_id, None).await;
    } else {
        // Cancelled, the pane's PTY task ends the group SIGTERM-first
        // (LENS-R-042). Its writer stays until the exit commits, or attach
        // would read the pane as never spawned and run it again. One whose
        // program already exited swept its group then.
        if let Some(token) = io_state.lock().await.shutdowns.remove(&claim.pane_id) {
            token.cancel();
        }
        if !group_ended(claim.ended.clone()).await {
            tracing::error!(
                pgid = claim.pgid,
                session_id = %session_id,
                "scratch reap: PTY task did not confirm its group ended; \
                 leaving the registry row (and the session) for the next \
                 daemon's startup reap"
            );
            return false;
        }
        let _ = graph.destroy_session(session_id, None).await;
    }
    {
        let mut state = io_state.lock().await;
        let pulse = state.teardown_panes(&[claim.pane_id], true);
        drop(state);
        pulse.bump();
    }

    audit
        .append(json!({
            "ts": iso_now(),
            "caller": shux_rpc::current_caller(),
            "method": "scratch.reap",
            "reason": reason,
            "session_id": session_id.to_string(),
            "pane_id": claim.pane_id.to_string(),
            "pgid": claim.pgid,
        }))
        .await;
    true
}

/// Whether the scratch's PTY task confirmed its group ended: its leader
/// reaped and nothing left in it. A task that ended without saying, never
/// said, or no channel at all is unconfirmed.
async fn group_ended(ended: Option<tokio::sync::watch::Receiver<Option<bool>>>) -> bool {
    #[cfg(test)]
    if TEST_FORCE_UNCONFIRMED_KILL.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    let Some(mut ended) = ended else {
        return false;
    };
    let said = tokio::time::timeout(
        crate::patience::peer_patience(),
        ended.wait_for(Option::is_some),
    );
    matches!(said.await, Ok(Ok(v)) if *v == Some(true))
}

/// Per-scratch reap timer (LENS-R-042 a/b): races `max_runtime_ms` against
/// the child's exit (then `post_exit_ttl_ms` more) and an explicit-kill
/// cancellation from `on_session_killed`. `biased` puts the explicit-kill
/// arm first so a simultaneous wake can never start a timer reap that an
/// explicit kill already owns (P5 round-1 claude N6); the `claim()` below
/// closes the remaining race window (both paths reap exactly once).
#[expect(clippy::too_many_arguments, reason = "independent inputs")]
async fn scratch_reaper(
    session_id: SessionId,
    pane_id: PaneId,
    exit_sub: shux_core::bus::Subscription,
    max_runtime_deadline: Instant,
    post_exit_ttl_ms: u32,
    graph: GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    registry: ScratchRegistry,
    explicit_kill: CancellationToken,
    // Audit reason when the DEADLINE arm fires: "max_runtime" for normal
    // scratch, "registry" for rows seeded from a prior daemon's unresolved
    // startup reap (P5 round-4 codex — that retry is a registry recovery,
    // not a runtime cap; the audit must say so).
    deadline_reason: &'static str,
) {
    #[expect(
        clippy::disallowed_methods,
        reason = "a scratch is reaped at its max-runtime deadline"
    )]
    let deadline = tokio::time::sleep_until(max_runtime_deadline.into());
    let reason = tokio::select! {
        biased;
        _ = explicit_kill.cancelled() => {
            // on_session_killed owns (or already finished) the reap.
            return;
        }
        _ = deadline => {
            deadline_reason
        }
        () = wait_for_pane_exit(exit_sub, pane_id, &graph) => {
            #[expect(
                clippy::disallowed_methods,
                reason = "an exited scratch is kept for its post-exit TTL, never past its deadline"
            )]
            let (deadline, ttl) = (
                tokio::time::sleep_until(max_runtime_deadline.into()),
                tokio::time::sleep(Duration::from_millis(post_exit_ttl_ms as u64)),
            );
            tokio::select! {
                biased;
                _ = explicit_kill.cancelled() => return,
                _ = deadline => deadline_reason,
                _ = ttl => "exit",
            }
        }
    };
    #[cfg(test)]
    test_hooks::maybe_pause(&test_hooks::PAUSE_BEFORE_REAP).await;
    // Reap-ownership claim: if an explicit kill got here first, back off.
    let Some(claim) = registry.claim(&session_id) else {
        return;
    };
    // Row removal LAST (codex B3), and ONLY on confirmed group death (P5
    // round-2 codex N3): an unconfirmed kill leaves the row — the ERROR is
    // logged inside reap_scratch, and the next daemon's startup reap owns
    // the retry.
    if reap_scratch(
        &claim,
        session_id,
        &graph,
        &io_state,
        &registry.audit,
        reason,
    )
    .await
    {
        registry.remove(&session_id);
    }
}

/// The session.kill handler has destroyed the graph session and started the
/// pane teardown. For a scratch this claims reap ownership (backing off if
/// the timer reaper already owns it), cancels that reaper, waits for the PTY
/// task to confirm its group ended, audits reason=explicit, and only then
/// removes the registry row. It signals nothing itself. It owns the reap once
/// called, so it must run to completion: its caller's route registers with
/// `register_to_completion`.
pub async fn on_session_killed(registry: &ScratchRegistry, session_id: SessionId) {
    let Some(claim) = registry.claim(&session_id) else {
        // Not a scratch session, or the timer reaper already owns the reap.
        return;
    };
    claim.explicit_kill.cancel();
    // Unconfirmed: the row stays, still claimed and persisted, for the next
    // daemon's startup reap; nothing is audited.
    if !group_ended(claim.ended).await {
        tracing::error!(
            pgid = claim.pgid,
            session_id = %session_id,
            "explicit scratch kill: PTY task did not confirm its group ended; \
             leaving the registry row for the next daemon's startup reap"
        );
        return;
    }
    registry
        .audit
        .append(json!({
            "ts": iso_now(),
            "caller": shux_rpc::current_caller(),
            "method": "scratch.reap",
            "reason": "explicit",
            "session_id": session_id.to_string(),
            "pane_id": claim.pane_id.to_string(),
            "pgid": claim.pgid,
        }))
        .await;
    registry.remove(&session_id);
}

// ── lens.run RPC (LENS-R-040/041/045/046) ────────────────────────────────

pub fn register_lens_run_method(
    builder: shux_rpc::RouterBuilder,
    graph: GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: CancellationToken,
    event_bus: EventBus,
    registry: ScratchRegistry,
) -> shux_rpc::RouterBuilder {
    builder.register_with_policy(
        // Spawns an arbitrary argv process — meaningfully more privileged
        // than the ContentRead tier the other four lens RPCs use (§5-§7).
        // No target entity exists to auto-allow ownership against before
        // creation, so this mirrors `state.apply`'s posture: grantable, but
        // never default-allow for plugins (LENS-R-050's `scratch:create`
        // scope maps onto the existing coarse Sensitivity tiers the same
        // way P2-P4's `pane:observe` intent mapped onto ContentRead — no
        // finer-grained scope strings exist in the permission model yet).
        // Caveat (accepted by both P5 reviewers): the grant NAME is
        // `lens.run`, not `scratch:create`, and a Grantable-granted plugin
        // inherits scratch-spawn authority — a pre-existing limit of the
        // 4-tier model, not new surface.
        "lens.run",
        Policy::fixed(Sensitivity::Grantable),
        move |params: Option<serde_json::Value>| {
            let graph = graph.clone();
            let io_state = io_state.clone();
            let cancel = cancel.clone();
            let event_bus = event_bus.clone();
            let registry = registry.clone();
            async move {
                handle_lens_run(
                    params.unwrap_or_default(),
                    graph,
                    io_state,
                    cancel,
                    event_bus,
                    registry,
                )
                .await
            }
        },
    )
}

async fn handle_lens_run(
    params: serde_json::Value,
    graph: GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: CancellationToken,
    event_bus: EventBus,
    registry: ScratchRegistry,
) -> Result<serde_json::Value, shux_rpc::RpcError> {
    let p = parse_lens_run_params(&params)?;

    // The core (reserve, create the session, spawn its PTY, commit the row,
    // arm the reaper) runs to completion: cut between those steps, it leaves
    // an unregistered scratch that nothing reaps. The `--wait` tail below
    // stays droppable.
    let (session_id, pane_id, revision, wait_sub) =
        shux_rpc::run_to_completion(spawn_scratch_core(
            p,
            graph.clone(),
            io_state.clone(),
            cancel,
            event_bus.clone(),
            registry,
        ))
        .await?;

    let mut result = json!({
        "session_id": session_id.to_string(),
        "pane_id": pane_id.to_string(),
        "revision": revision,
    });

    if let Some(sub) = wait_sub {
        // `-1` for anything but a code: a signal (named beside it), a pane
        // killed first, an exit that could not be observed, or a daemon
        // shutting down under the wait.
        let exit =
            crate::rpc::wait_exit::wait_exit(&graph, &io_state, &event_bus, sub, pane_id, None)
                .await
                .unwrap_or_default();
        result["exit_code"] = exit.get("exit_code").cloned().unwrap_or(json!(-1));
        if let Some(signal) = exit.get("signal") {
            result["signal"] = signal.clone();
        }
    }

    Ok(result)
}

/// Test pause points for the N1 cancellation tests: a slot, when armed,
/// makes the core signal `reached` and block until `release` — so a test
/// can drop the dispatching future at an exact interior point and prove
/// the shielded core still completes. nextest's process-per-test isolates
/// the statics.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::sync::Notify;

    pub(crate) struct Pause {
        pub reached: Notify,
        pub release: Notify,
    }

    impl Pause {
        pub(crate) fn arm(slot: &StdMutex<Option<Arc<Pause>>>) -> Arc<Pause> {
            let p = Arc::new(Pause {
                reached: Notify::new(),
                release: Notify::new(),
            });
            *slot.lock().unwrap() = Some(p.clone());
            p
        }
    }

    /// Between graph-session creation and PTY spawn.
    pub(crate) static PAUSE_AFTER_CREATE: StdMutex<Option<Arc<Pause>>> = StdMutex::new(None);
    /// Between PTY spawn and registry commit.
    pub(crate) static PAUSE_BEFORE_COMMIT: StdMutex<Option<Arc<Pause>>> = StdMutex::new(None);
    /// In a reaper whose deadline or TTL has fired, before it reaps.
    pub(crate) static PAUSE_BEFORE_REAP: StdMutex<Option<Arc<Pause>>> = StdMutex::new(None);

    pub(crate) async fn maybe_pause(slot: &StdMutex<Option<Arc<Pause>>>) {
        let armed = slot.lock().unwrap().clone();
        if let Some(p) = armed {
            p.reached.notify_one();
            p.release.notified().await;
        }
    }
}

/// The non-idempotent core of `lens.run` (see the shield comment in
/// `handle_lens_run`): reserve quota → create the graph session → spawn
/// the PTY → commit the registry row + arm the reaper → audit. Runs as its
/// own task so client disconnect can never leave a partially-created
/// scratch behind; every failure path inside rolls back completely (the
/// reservation by Drop, the session by explicit destroy).
async fn spawn_scratch_core(
    p: LensRunParams,
    graph: GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: CancellationToken,
    event_bus: EventBus,
    registry: ScratchRegistry,
) -> Result<(SessionId, PaneId, u64, Option<shux_core::bus::Subscription>), shux_rpc::RpcError> {
    // LENS-R-043: atomic check-and-reserve BEFORE any allocation (codex
    // B1 — a bare len() check raced concurrent lens.run calls past the
    // quota). The reservation releases itself on EVERY early return below
    // (Drop) and converts into the committed row on success.
    let reservation = registry.try_reserve().map_err(|(current, max)| {
        shux_rpc::RpcError::resource_exhausted("scratch_session", current, max)
    })?;

    let cwd = p
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));

    // Subscribe to pane-exit events BEFORE the graph/PTY allocation exists,
    // so a fast-exiting command (F6: prints BYE, exits 42) can never race
    // ahead of the listener (happens-before by construction — both
    // subscriptions below are created strictly before `spawn_pane_pty`
    // returns, which is strictly before the PTY task can publish the
    // event).
    let exit_sub_for_reaper = event_bus.subscribe_filtered(vec!["pane.exited".to_string()]);
    let exit_sub_for_wait = p
        .wait
        .then(|| event_bus.subscribe_filtered(vec!["pane.exited".to_string()]));

    // DEC-21: allocate session+window+pane via the SAME internal graph
    // entrypoint session.create/ensure use — but there is no public
    // scratch parameter on it and this is the ONLY caller with a path to
    // it that then execs argv directly (no shell, ever).
    let scratch_name = format!("__scratch-{}", uuid::Uuid::new_v4());
    let session_id = graph
        .create_scratch_session(scratch_name, cwd.clone(), p.argv.clone())
        .await
        .map_err(|e| match e {
            // Refused before anything changed: the caller may send it on.
            shux_core::graph::GraphError::Retired | shux_core::graph::GraphError::Shutdown => {
                crate::rpc::convert::graph_error_to_rpc(e)
            }
            e => shux_rpc::RpcError::internal(&format!("scratch allocation failed: {e}")),
        })?;

    #[cfg(test)]
    test_hooks::maybe_pause(&test_hooks::PAUSE_AFTER_CREATE).await;

    let snap = graph.snapshot();
    let pane_id = snap
        .sessions
        .get(&session_id)
        .and_then(|s| s.windows.first())
        .and_then(|wid| snap.windows.get(wid))
        .map(|w| w.active_pane);
    let Some(pane_id) = pane_id else {
        let _ = graph.destroy_session(session_id, None).await;
        return Err(shux_rpc::RpcError::internal(
            "scratch session created with no pane",
        ));
    };
    drop(snap);

    let size = shux_pty::handle::PtySize::new(p.cols, p.rows);
    // Task 083: when a cast path is requested, arm the recorder AT SPAWN (before the read loop)
    // so the child's first bytes are captured. A failed open rolls back the allocation (the cast
    // is the caller's declared deliverable — silently dropping it would ship a lie).
    let cast_recorder = match p.cast {
        Some(cast_path) => {
            let recordings = io_state.lock().await.recordings.clone();
            match recordings.prepare(&cast_path, true, None).await {
                Ok(rec) => Some(rec),
                Err(e) => {
                    let _ = graph.destroy_session(session_id, None).await;
                    return Err(shux_rpc::RpcError::internal(&format!(
                        "cast recorder open failed: {e}"
                    )));
                }
            }
        }
        None => None,
    };
    let (ended_tx, ended) = tokio::sync::watch::channel(None);
    {
        let mut io = io_state.lock().await;
        io.scratch_ends.insert(pane_id, ended_tx);
        // A scratch pane keeps its declared size, whoever attaches to it.
        io.clients.pin(pane_id);
    }
    let spawn_result = crate::pane_spawn::spawn_pane_pty_with_recorder(
        pane_id,
        cwd,
        p.argv.clone(),
        size,
        p.env,
        p.env_clear,
        io_state.clone(),
        cancel.clone(),
        graph.clone(),
        cast_recorder,
    )
    .await;

    if let Err(e) = spawn_result {
        // LENS-R-040/045: SPAWN_FAILED rolls back the allocation completely
        // — no session, no pane, no PTY, absent from `--include-scratch`
        // (and the quota reservation releases via Drop).
        {
            let mut io = io_state.lock().await;
            io.scratch_ends.remove(&pane_id);
            io.clients.unpin(pane_id);
        }
        let _ = graph.destroy_session(session_id, None).await;
        return Err(shux_rpc::RpcError::spawn_failed(&e.to_string()));
    }

    let pgid = {
        // The PTY child is its own process group leader (setsid in
        // pre_exec, shux-pty/handle.rs), so pid == pgid. `spawn_pane_pty`
        // records the pid in `PaneIoState.pty_pids` under the same lock it
        // inserts every other per-pane state into, so this read is always
        // consistent with the spawn we just awaited.
        let state = io_state.lock().await;
        state.pty_pids.get(&pane_id).copied().unwrap_or(0)
    };
    if pgid == 0 {
        // Should be unreachable (spawn succeeded ⇒ pid recorded), but a 0
        // must NEVER be persisted: killpg(0) signals the daemon's own
        // group (claude N5). Roll back rather than register an unkillable
        // row.
        tracing::error!(%pane_id, "lens.run: spawned pane has no recorded pgid; rolling back");
        let _ = graph.destroy_session(session_id, None).await;
        let mut state = io_state.lock().await;
        let pulse = state.teardown_panes(&[pane_id], true);
        drop(state);
        pulse.bump();
        return Err(shux_rpc::RpcError::internal(
            "scratch spawn lost its process id",
        ));
    }
    // LENS-R-044 (codex M4, adjudicated): record the leader's OS start
    // token so a future startup reap can tell this process apart from a
    // recycled PID. Best-effort — 0 means "unknown" (startup reap then
    // falls back to liveness-only).
    let start_time = process_start_token(pgid).unwrap_or(0);

    #[cfg(test)]
    test_hooks::maybe_pause(&test_hooks::PAUSE_BEFORE_COMMIT).await;

    let now = SystemTime::now();
    let created_at_unix_ms = unix_ms(now);
    let max_runtime_deadline = Instant::now() + Duration::from_millis(p.max_runtime_ms as u64);
    let max_runtime_deadline_unix_ms = created_at_unix_ms + p.max_runtime_ms as u64;
    let explicit_kill = CancellationToken::new();

    // Commit the reservation into the registry row BEFORE spawning the
    // reaper task: the reaper can call `registry.claim/remove` as soon as
    // one of its branches fires, and "insert happens-before any matching
    // remove" must hold by construction, not by timing.
    reservation.commit(
        session_id,
        ScratchState {
            pane_id,
            pgid,
            start_time,
            created_at_unix_ms,
            max_runtime_deadline_unix_ms,
            inherited: false,
            ended: Some(ended),
            explicit_kill: explicit_kill.clone(),
            claimed: false,
        },
    );

    // Fire-and-forget: nothing joins this task. Cancelling `explicit_kill`
    // (via `on_session_killed`) is how a caller makes it return promptly;
    // otherwise it runs until one of its own timer/event branches fires.
    tokio::spawn(scratch_reaper(
        session_id,
        pane_id,
        exit_sub_for_reaper,
        max_runtime_deadline,
        p.post_exit_ttl_ms,
        graph.clone(),
        io_state.clone(),
        registry.clone(),
        explicit_kill,
        "max_runtime",
    ));

    registry
        .audit
        .append(json!({
            "ts": iso_now(),
            "caller": shux_rpc::current_caller(),
            "method": "scratch.create",
            "session_id": session_id.to_string(),
            "pane_id": pane_id.to_string(),
            "pgid": pgid,
            "argv": p.argv,
            "cols": p.cols,
            "rows": p.rows,
        }))
        .await;

    let revision = {
        let state = io_state.lock().await;
        state
            .vts
            .get(&pane_id)
            .map(|vt| vt.content_revision())
            .unwrap_or(1)
    };

    Ok((session_id, pane_id, revision, exit_sub_for_wait))
}

// ── test hooks ───────────────────────────────────────────────────────────

#[cfg(test)]
impl ScratchRegistry {
    /// Occupy `n` quota slots without any real scratch behind them (quota
    /// concurrency tests: fill to `SCRATCH_QUOTA - 1`, then race real
    /// `lens.run` calls for the last slot).
    pub fn test_occupy(&self, n: usize) {
        self.lock_inner().reserved += n;
    }

    /// Current `rows + reserved + opaque` total (quota accounting
    /// observable — mirrors `try_reserve`'s arithmetic exactly).
    pub fn test_total(&self) -> usize {
        let inner = self.lock_inner();
        inner.rows.len() + inner.reserved + inner.opaque_unresolved.len()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A bus this small drops an exit behind a handful of later events.
    pub(crate) fn lagging_bus() -> EventBus {
        EventBus::with_config(shux_core::bus::EventBusConfig {
            broadcast_capacity: 2,
            ..Default::default()
        })
    }

    /// Buries everything before it under events the waiter filters out.
    pub(crate) fn flood(bus: &EventBus, pane: PaneId) {
        for _ in 0..8 {
            bus.publish(EventData::PaneBell {
                pane_id: pane,
                window_id: shux_core::model::WindowId::new(),
                session_id: SessionId::new(),
            });
        }
    }

    #[tokio::test]
    async fn an_exit_lost_to_a_lagging_subscription_is_still_seen() {
        let h = crate::rpc::test_harness::RpcHarness::with_bus(lagging_bus());
        let (_s, _w, pane) = h.seed_session("lagged-exit").await;
        let sub = h.bus.subscribe_filtered(vec!["pane.exited".to_string()]);
        h.graph.set_pane_exit_status(pane, 7).await.unwrap();
        flood(&h.bus, pane);
        tokio::time::timeout(
            shux_testkit::BUDGET,
            wait_for_pane_exit(sub, pane, &h.graph),
        )
        .await
        .expect("an exit the subscription lagged past was never seen");
        h.stop().await;
    }

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn test_registry(dir: &Path) -> ScratchRegistry {
        let audit = LensAuditLog::open(dir);
        ScratchRegistry::new(dir, audit)
    }

    fn dummy_state(pgid: u32) -> ScratchState {
        ScratchState {
            pane_id: PaneId::new(),
            pgid,
            start_time: 12345,
            created_at_unix_ms: 1,
            max_runtime_deadline_unix_ms: 2,
            inherited: false,
            ended: None,
            explicit_kill: CancellationToken::new(),
            claimed: false,
        }
    }

    // ── B1: atomic quota reservation ────────────────────────────────────

    #[test]
    fn reserve_admits_exactly_one_at_the_last_slot() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        reg.test_occupy(SCRATCH_QUOTA - 1);
        // Two racers at 15/16: exactly one reservation may win, atomically.
        let a = reg.try_reserve();
        let b = reg.try_reserve();
        assert!(a.is_ok() != b.is_ok(), "exactly one racer wins the slot");
        let (current, max) = match (a, b) {
            (Ok(_keep), Err(e)) | (Err(e), Ok(_keep)) => e,
            _ => unreachable!("asserted exactly-one above"),
        };
        assert_eq!(current, SCRATCH_QUOTA);
        assert_eq!(max, SCRATCH_QUOTA);
    }

    #[test]
    fn dropped_reservation_releases_its_slot() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        reg.test_occupy(SCRATCH_QUOTA - 1);
        {
            let r = reg.try_reserve().expect("slot free");
            assert_eq!(reg.test_total(), SCRATCH_QUOTA);
            drop(r); // failure path: rollback without commit
        }
        assert_eq!(reg.test_total(), SCRATCH_QUOTA - 1);
        assert!(reg.try_reserve().is_ok(), "released slot is reusable");
    }

    #[test]
    fn committed_reservation_becomes_a_row_without_double_counting() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        let r = reg.try_reserve().expect("reserve");
        let id = SessionId::new();
        r.commit(id, dummy_state(4242));
        assert_eq!(reg.test_total(), 1, "one row, zero reserved");
        assert!(reg.ids().contains(&id));
    }

    // ── B2: crash-safe persist + corrupt preservation ───────────────────

    #[test]
    fn persist_is_atomic_rename_and_leaves_no_temp_file() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        let r = reg.try_reserve().expect("reserve");
        r.commit(SessionId::new(), dummy_state(777));

        let path = dir.path().join("scratch-registry.json");
        let tmp = path.with_extension("json.tmp");
        assert!(path.exists(), "registry persisted");
        assert!(!tmp.exists(), "no temp residue after rename");
        let rows: Vec<RegistryRow> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .expect("persisted registry is valid JSON");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pgid, 777);
        assert_eq!(rows[0].start_time, 12345);

        // Second persist overwrites atomically (rename over existing).
        let r2 = reg.try_reserve().expect("reserve 2");
        r2.commit(SessionId::new(), dummy_state(888));
        let rows: Vec<RegistryRow> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .expect("still valid JSON after overwrite");
        assert_eq!(rows.len(), 2);
        assert!(!tmp.exists());
    }

    /// Files under `dir` whose name marks them as preserved corrupt
    /// registries (`scratch-registry.json.corrupt.<unix_ms>`).
    fn corrupt_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".json.corrupt."))
            })
            .collect()
    }

    #[tokio::test]
    async fn startup_reap_preserves_corrupt_registry_as_evidence() {
        let dir = tmpdir();
        let path = dir.path().join("scratch-registry.json");
        // A crash mid-write leaves truncated JSON.
        let truncated = "[{\"session_id\": \"abc\", \"pgid\": 12";
        std::fs::write(&path, truncated).unwrap();

        let audit = LensAuditLog::open(dir.path());
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(unresolved.is_empty(), "corrupt file resolves nothing");
        assert_eq!(killed, 0, "corrupt registry kills nothing");
        assert!(!path.exists(), "original name freed for the new daemon");
        let preserved = corrupt_files(dir.path());
        assert_eq!(preserved.len(), 1, "evidence preserved (timestamped)");
        assert_eq!(
            std::fs::read_to_string(&preserved[0]).unwrap(),
            truncated,
            "evidence bytes untouched"
        );

        // P5 round-2 codex minor: a SECOND corrupt startup must not
        // overwrite the first evidence file.
        std::fs::write(&path, "{second corruption").unwrap();
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(
            unresolved.is_empty(),
            "second corrupt startup resolves nothing"
        );
        assert_eq!(killed, 0);
        let preserved = corrupt_files(dir.path());
        assert_eq!(
            preserved.len(),
            2,
            "repeated corrupt startups keep distinct evidence files: {preserved:?}"
        );
    }

    /// Where link(2) is refused (no hard links on the filesystem, or a
    /// registry another uid owns under protected_hardlinks) the evidence is
    /// still moved aside, never left for the next persist to overwrite.
    #[test]
    fn corrupt_evidence_survives_a_filesystem_without_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scratch-registry.json");
        let now = SystemTime::now();
        let eperm = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(nix::libc::EPERM));
        std::fs::write(&path, "{first").unwrap();
        let first = preserve_corrupt_registry_with(&path, now, eperm)
            .expect("a filesystem that refuses link(2) left the evidence in place");
        std::fs::write(&path, "{second").unwrap();
        let second = preserve_corrupt_registry_with(&path, now, eperm).unwrap();
        assert_ne!(first, second, "the fallback reused a taken name");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "{second");
        assert!(!path.exists(), "the corrupt registry was not moved aside");
    }

    /// Evidence linked aside counts as preserved even if the original is gone
    /// by the time it is unlinked.
    #[test]
    fn evidence_linked_then_original_vanished_is_reported_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scratch-registry.json");
        std::fs::write(&path, "{evidence").unwrap();
        let link_then_vanish = |a: &Path, b: &Path| {
            std::fs::hard_link(a, b)?;
            std::fs::remove_file(a)
        };
        let kept = preserve_corrupt_registry_with(&path, SystemTime::now(), link_then_vanish)
            .expect("evidence was linked aside but reported as not preserved");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{evidence");
    }

    /// Evidence linked aside is preserved even when the original cannot then be
    /// removed; the next startup only preserves it again.
    #[test]
    fn evidence_linked_but_original_kept_is_reported_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scratch-registry.json");
        std::fs::write(&path, "{evidence").unwrap();
        // A directory in the original's place makes its removal fail.
        let link_then_block = |a: &Path, b: &Path| {
            std::fs::hard_link(a, b)?;
            std::fs::remove_file(a)?;
            std::fs::create_dir(a)
        };
        let kept = preserve_corrupt_registry_with(&path, SystemTime::now(), link_then_block)
            .expect("evidence was linked aside but reported as not preserved");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{evidence");
    }

    /// A clock stuck on one millisecond still never runs out of names.
    #[test]
    fn a_stuck_clock_never_runs_out_of_evidence_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scratch-registry.json");
        std::fs::write(path.with_extension("json.corrupt.0"), "{0").unwrap();
        for n in 1..=1000 {
            std::fs::write(path.with_extension(format!("json.corrupt.0.{n}")), "{n").unwrap();
        }
        std::fs::write(&path, "{1001").unwrap();
        let kept = preserve_corrupt_registry(&path, UNIX_EPOCH)
            .unwrap_or_else(|e| panic!("startup 1002 on a stuck clock lost its evidence: {e}"));
        assert_eq!(kept, path.with_extension("json.corrupt.0.1001"));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{1001");
    }

    /// Two corrupt startups in the same millisecond, or a clock stepped back
    /// onto one already used, must still keep both files.
    #[test]
    fn corrupt_evidence_is_never_overwritten_by_a_same_millisecond_startup() {
        let dir = tmpdir();
        let path = dir.path().join("scratch-registry.json");
        let now = SystemTime::now();
        std::fs::write(&path, "{first").unwrap();
        let first = preserve_corrupt_registry(&path, now).unwrap();
        std::fs::write(&path, "{second").unwrap();
        let second = preserve_corrupt_registry(&path, now).unwrap();
        assert_ne!(first, second, "the second startup reused the first's name");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "{second");
        assert_eq!(corrupt_files(dir.path()).len(), 2);
    }

    // ── M4: start-token match ───────────────────────────────────────────

    /// Spawn a real throwaway process in its OWN process group (so the
    /// kill paths under test can never signal the test runner's group).
    fn spawn_group_leader() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("300")
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep group leader")
    }

    fn write_registry_row(dir: &Path, pgid: u32, start_time: u64) {
        let rows = vec![RegistryRow {
            session_id: SessionId::new().to_string(),
            pgid,
            start_time,
            created_at: 1,
            max_runtime_deadline: 2,
        }];
        std::fs::write(
            dir.join("scratch-registry.json"),
            serde_json::to_vec_pretty(&rows).unwrap(),
        )
        .unwrap();
    }

    fn pid_alive(pid: u32) -> bool {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        kill(Pid::from_raw(pid as i32), None).is_ok()
    }

    #[tokio::test]
    async fn startup_reap_spares_mismatched_start_token_but_clears_the_row() {
        let dir = tmpdir();
        let mut child = spawn_group_leader();
        let pid = child.id();
        let real_token = process_start_token(pid).expect("start token of live child");
        // Recycled-PID simulation: recorded token differs from the live one.
        write_registry_row(dir.path(), pid, real_token + 1);

        let audit = LensAuditLog::open(dir.path());
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(
            unresolved.is_empty(),
            "a spared recycled-PID row is resolved (dropped)"
        );
        assert_eq!(killed, 0, "mismatched start token must not kill");
        assert!(pid_alive(pid), "innocent recycled-PID process survives");
        assert!(
            !dir.path().join("scratch-registry.json").exists(),
            "row still cleared with the registry file"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// The live reap path holds the same line as the startup reap: once the
    /// scratch's leader is reaped, its pid may lead someone else's group. A
    /// process on that pid with another start token is never signalled.
    #[tokio::test]
    async fn an_explicit_kill_spares_a_group_that_reused_the_scratch_pgid() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        let mut stranger = spawn_group_leader();
        let pid = stranger.id();
        let token = process_start_token(pid).expect("start token of live child");
        let id = SessionId::new();
        let mut state = dummy_state(pid);
        state.start_time = token + 1;
        reg.try_reserve().expect("reserve").commit(id, state);
        on_session_killed(&reg, id).await;

        // Our own child: a signalled one is a zombie that still answers kill(0).
        let ended = stranger.try_wait().expect("try_wait");
        let _ = stranger.kill();
        let _ = stranger.wait();
        assert!(
            ended.is_none(),
            "the explicit kill signalled a group that is not the scratch's: {ended:?}"
        );
    }

    /// A PTY task slow to confirm its group ended, as on a loaded machine,
    /// still has the scratch reaped once it does: the row is not stranded.
    #[tokio::test]
    async fn an_explicit_kill_confirmed_late_still_reaps_the_row() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        let id = SessionId::new();
        let (ended_tx, ended_rx) = tokio::sync::watch::channel(None);
        let mut state = dummy_state(1);
        state.ended = Some(ended_rx);
        reg.try_reserve().expect("reserve").commit(id, state);

        let kill = tokio::spawn({
            let reg = reg.clone();
            async move { on_session_killed(&reg, id).await }
        });
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        // Let the kill see the clock before the confirmation arrives.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::resume();
        let _ = ended_tx.send(Some(true));
        kill.await.expect("kill task");
        assert!(
            !reg.lock_inner().rows.contains_key(&id),
            "a group confirmed ended after 6s left its row stranded"
        );
    }

    /// A row with no recorded start token proves nothing about whose group
    /// its pgid now names, so the startup reap never signals it.
    #[tokio::test]
    async fn startup_reap_never_signals_a_row_with_no_start_token() {
        let dir = tmpdir();
        let mut child = spawn_group_leader();
        write_registry_row(dir.path(), child.id(), 0);
        let audit = LensAuditLog::open(dir.path());
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        // Our own child: a signalled one is a zombie that still answers kill(0).
        let ended = child.try_wait().expect("try_wait");
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!((killed, ended), (0, None), "a tokenless row was signalled");
        assert_eq!(
            unresolved.len(),
            1,
            "a live group nothing proves is ours was dropped as resolved"
        );
    }

    #[tokio::test]
    async fn startup_reap_kills_on_matching_start_token() {
        let dir = tmpdir();
        let mut child = spawn_group_leader();
        let pid = child.id();
        let token = process_start_token(pid).expect("start token of live child");
        write_registry_row(dir.path(), pid, token);

        // Reap the child CONCURRENTLY, like production: the daemon's PTY
        // task (the parent) reaps its child as it dies, so the death
        // probe sees ESRCH. A test-held zombie now honestly probes
        // Denied (PR #92 greptile P2 errno mapping) and would read as
        // Unconfirmed — which is the truth for a never-reaped group.
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        let audit = LensAuditLog::open(dir.path());
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(
            unresolved.is_empty(),
            "a confirmed kill leaves nothing unresolved"
        );
        assert_eq!(killed, 1, "matching start token reaps the group");
        reaper.join().expect("reaper thread");
        assert!(!pid_alive(pid), "group leader killed");
        assert!(!dir.path().join("scratch-registry.json").exists());
        // Audit entry with reason=registry landed and the chain verifies.
        let n = verify_chain(&dir.path().join("lens-audit.ndjson")).expect("chain verifies");
        assert_eq!(n, 1);
    }

    // ── N2 (round 2): leader-gone groups still get reaped ───────────────

    #[tokio::test]
    async fn startup_reap_kills_orphaned_descendants_when_leader_is_gone() {
        // `sh -c 'sleep 300 & exit'` in its own group: the leader exits
        // immediately, the sleep survives IN THE GROUP — the exact shape
        // codex N2 proved the old start-token gate orphaned (token None →
        // skip). A pgid stays allocated while any member lives, so the
        // group probe must kill it.
        use std::os::unix::process::CommandExt;
        let dir = tmpdir();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 300 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn leader-exits group");
        let pgid = child.id();
        // Reap the leader zombie so only the live sleep keeps the group
        // alive (a zombie leader would also hold it, masking the point).
        let _ = child.wait();
        assert!(
            process_start_token(pgid).is_none(),
            "leader must be gone (start token unreadable)"
        );
        {
            use nix::sys::signal::killpg;
            use nix::unistd::Pid;
            assert!(
                killpg(Pid::from_raw(pgid as i32), None).is_ok(),
                "group must still be alive via the surviving descendant"
            );
        }

        // Row recorded with a real (nonzero) token — by restart time the
        // leader is unreadable, which is precisely the (recorded, None) arm.
        write_registry_row(dir.path(), pgid, 98765);
        let audit = LensAuditLog::open(dir.path());
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(
            unresolved.is_empty(),
            "a reaped leader-gone group leaves nothing unresolved"
        );
        assert_eq!(killed, 1, "leader-gone live group must be reaped");
        {
            use nix::sys::signal::killpg;
            use nix::unistd::Pid;
            assert!(
                killpg(Pid::from_raw(pgid as i32), None).is_err(),
                "descendant sleep killed with the group"
            );
        }
        assert!(!dir.path().join("scratch-registry.json").exists());
    }

    // ── N5: pgid 0 guard ────────────────────────────────────────────────

    #[tokio::test]
    async fn kill_sequence_refuses_pgid_zero() {
        // killpg(0) would signal OUR own process group; the guard must
        // refuse before any signal is sent (the test surviving IS the
        // assertion). AlreadyDead = "nothing this caller may kill".
        assert_eq!(
            kill_pgid_lens_sequence(0, 0).await,
            KillOutcome::AlreadyDead
        );
    }

    // ── N3 (round 2): honest kill confirmation ──────────────────────────

    #[tokio::test]
    async fn forced_unconfirmed_kill_is_reported_honestly() {
        use std::sync::atomic::Ordering;
        TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        assert_eq!(
            kill_pgid_lens_sequence(12345, 0).await,
            KillOutcome::Unconfirmed,
            "forced path reports Unconfirmed, never a false kill"
        );
        // kill_confirmed retries once, stays honest, returns false.
        assert!(
            !kill_confirmed(12345, 0).await,
            "unconfirmed death must not read as confirmed"
        );
        TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
    }

    // ── N3 at the STARTUP path (round 3): unconfirmed rows re-persist ───

    #[tokio::test]
    async fn startup_reap_repersists_unconfirmed_rows_for_the_next_restart() {
        use std::sync::atomic::Ordering;
        let dir = tmpdir();
        let path = dir.path().join("scratch-registry.json");
        // A REAL live group, so the second (unforced) startup genuinely
        // reaps something. Reaped concurrently, like production (see
        // startup_reap_kills_on_matching_start_token).
        let mut child = spawn_group_leader();
        let pid = child.id();
        let token = process_start_token(pid).expect("start token of live child");
        write_registry_row(dir.path(), pid, token);
        let audit = LensAuditLog::open(dir.path());
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        // First startup: the kill sequence is forced Unconfirmed — the row
        // must survive (re-persisted), with NO reap audit (round 3: the
        // old unconditional delete made a stubborn group invisible to all
        // future restart reaps — the B3-class hole at startup).
        TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert_eq!(
            unresolved.len(),
            1,
            "the unconfirmed row is returned for seeding"
        );
        assert_eq!(unresolved[0].pgid, pid, "returned row is the original");
        TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
        assert_eq!(killed, 0, "unconfirmed rows are not counted as killed");
        assert!(
            path.exists(),
            "registry survives an unconfirmed startup reap"
        );
        let survivors: Vec<RegistryRow> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
                .expect("re-persisted registry is valid JSON");
        assert_eq!(survivors.len(), 1, "the unresolved row was re-persisted");
        assert_eq!(survivors[0].pgid, pid);
        let audit_path = dir.path().join("lens-audit.ndjson");
        let reap_audits = std::fs::read_to_string(&audit_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["method"] == "scratch.reap")
            .count();
        assert_eq!(reap_audits, 0, "no reap audit for an unresolved row");

        // Second startup, flag cleared: the retry reaps for real (the
        // reaper thread reaps the dying child so the probe confirms).
        let (killed, unresolved) = ScratchRegistry::startup_reap(dir.path(), &audit).await;
        assert!(
            unresolved.is_empty(),
            "the confirmed retry resolves the row"
        );
        assert_eq!(killed, 1, "the re-persisted row is reaped on retry");
        reaper.join().expect("reaper thread");
        assert!(!pid_alive(pid), "group leader killed on the retry");
        assert!(!path.exists(), "registry removed once every row resolved");
        assert!(
            std::fs::read_to_string(&audit_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .any(|e| e["method"] == "scratch.reap" && e["reason"] == "registry"),
            "the completed retry IS audited"
        );
    }

    // ── M3: validate before casting ─────────────────────────────────────

    #[test]
    fn params_reject_u16_wrapping_cols() {
        // 66000 % 65536 = 464 — the wrap would land back inside a legal-
        // looking range for a u16 comparison done after the cast.
        let err = parse_lens_run_params(&json!({"argv": ["sleep"], "cols": 66000}))
            .expect_err("66000 cols must be INVALID_PARAMS");
        assert_eq!(err.code, -32602);
        let err = parse_lens_run_params(&json!({"argv": ["sleep"], "rows": 65536 + 24}))
            .expect_err("wrapped rows must be INVALID_PARAMS");
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn params_reject_u32_wrapping_ttl_and_runtime() {
        // 2^32 + 1 wraps to 1 through `as u32`.
        let err = parse_lens_run_params(
            &json!({"argv": ["sleep"], "post_exit_ttl_ms": 4_294_967_297u64}),
        )
        .expect_err("wrapped ttl must be INVALID_PARAMS");
        assert_eq!(err.code, -32602);
        let err =
            parse_lens_run_params(&json!({"argv": ["sleep"], "max_runtime_ms": 4_294_967_297u64}))
                .expect_err("wrapped max_runtime must be INVALID_PARAMS");
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn params_reject_wrong_types_strictly() {
        // P3 strict-typing rule: present-but-mistyped is an error, never
        // a silent default.
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "cols": "80"}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "rows": 24.5}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "post_exit_ttl_ms": true}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "max_runtime_ms": -1}))
                .unwrap_err()
                .code,
            -32602
        );
    }

    #[test]
    fn params_reject_non_string_argv_and_env_elements() {
        // PR #92 codex P2 + greptile P1: a filter_map silently dropped
        // non-string argv elements — {"argv":["sh",null,"-c","cmd"]}
        // spawned a DIFFERENT command than requested. Strict typing:
        // -32602, never a mutated command.
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sh", null, "-c", "cmd"]}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sh", 42]}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sh", true]}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sh", ["nested"]]}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": "not-an-array"}))
                .unwrap_err()
                .code,
            -32602
        );
        // Same rule for env values.
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "env": {"K": 1}}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "env": {"K": null}}))
                .unwrap_err()
                .code,
            -32602
        );
        assert_eq!(
            parse_lens_run_params(&json!({"argv": ["sleep"], "env": "not-an-object"}))
                .unwrap_err()
                .code,
            -32602
        );
        // Well-typed shapes still pass.
        let p = parse_lens_run_params(&json!({"argv": ["sh", "-c", "cmd"], "env": {"K": "v"}}))
            .expect("well-typed argv/env accepted");
        assert_eq!(p.argv, vec!["sh", "-c", "cmd"]);
        assert_eq!(p.env, vec![("K".to_string(), "v".to_string())]);
    }

    // ── EPERM-aware probe (PR #92 greptile P2) ──────────────────────────

    #[tokio::test]
    async fn denied_probe_reports_unconfirmed_never_already_dead() {
        // A permission-denied probe means the group EXISTS — treating it
        // as AlreadyDead cleared the registry row and silently orphaned
        // it. A real EPERM group needs a foreign-user process, so the
        // PROBE is injected while the signals stay real: they target a
        // group we own (so nothing innocent is signaled), and with every
        // probe forced Denied the sequence can never confirm the death.
        let mut child = spawn_group_leader();
        let pgid = child.id();
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        *TEST_FORCE_PROBE_DENIED.lock().unwrap() = Some(pgid);
        assert_eq!(
            kill_pgid_lens_sequence(pgid, process_start_token(pgid).expect("token")).await,
            KillOutcome::Unconfirmed,
            "denied probe must map to Unconfirmed (row survives), never AlreadyDead"
        );
        *TEST_FORCE_PROBE_DENIED.lock().unwrap() = None;
        reaper.join().expect("reaper thread"); // the real signals did land
    }

    #[test]
    fn params_defaults_and_boundaries_accepted() {
        let p = parse_lens_run_params(&json!({"argv": ["sleep"]})).expect("defaults");
        assert_eq!((p.cols, p.rows), (80, 24));
        assert_eq!(p.post_exit_ttl_ms, 30_000);
        assert_eq!(p.max_runtime_ms, 3_600_000);
        let p = parse_lens_run_params(&json!({
            "argv": ["sleep"], "cols": 500, "rows": 200,
            "post_exit_ttl_ms": 300_000, "max_runtime_ms": 86_400_000
        }))
        .expect("max bounds accepted");
        assert_eq!((p.cols, p.rows), (500, 200));
        assert_eq!(p.post_exit_ttl_ms, 300_000);
        assert_eq!(p.max_runtime_ms, 86_400_000);
    }

    // ── M2: audit chain (concurrency, rotation, verification) ──────────

    #[test]
    fn audit_chain_verifies_and_detects_tampering() {
        let dir = tmpdir();
        let audit = LensAuditLog::open(dir.path());
        for i in 0..5 {
            audit.append_blocking(
                json!({"ts": iso_now(), "caller": "uds", "method": "scratch.create", "i": i}),
            );
        }
        let path = dir.path().join("lens-audit.ndjson");
        assert_eq!(verify_chain(&path).expect("clean chain verifies"), 5);

        // Tamper one byte in the middle entry's payload.
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replacen("\"i\":2", "\"i\":9", 1);
        assert_ne!(text, tampered, "tamper applied");
        std::fs::write(&path, tampered).unwrap();
        assert!(
            verify_chain(&path).is_err(),
            "tampered chain must fail verification"
        );
    }

    // ── prefix deletion (round 3): the anchor is never self-declared ────

    #[test]
    fn audit_prefix_deletion_is_detected() {
        let dir = tmpdir();
        let audit = LensAuditLog::open(dir.path());
        for i in 0..5 {
            audit.append_blocking(
                json!({"ts": iso_now(), "caller": "uds", "method": "scratch.create", "i": i}),
            );
        }
        let path = dir.path().join("lens-audit.ndjson");
        assert_eq!(verify_chain(&path).expect("intact log verifies"), 5);

        // Delete the first 2 lines: the remaining chain is internally
        // consistent, but its first entry's prev_hash is neither genesis
        // nor a rotation continuation — a freely-adopted anchor used to
        // wave this through (codex round-3 minor).
        let text = std::fs::read_to_string(&path).unwrap();
        let truncated: String = text.lines().skip(2).map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, truncated).unwrap();
        let err = verify_chain(&path).expect_err("prefix deletion must fail");
        assert!(
            err.contains("unjustified chain anchor"),
            "failure names the unjustified anchor: {err}"
        );
        // The set walker applies the same strictness to its oldest file.
        let err = verify_chain_set(&path).expect_err("set walk rejects it too");
        assert!(err.contains("unjustified chain anchor"), "{err}");
    }

    /// An append waiting on the audit lock does not hold an async worker: on
    /// a one-worker runtime, another task still runs while the lock is held.
    #[tokio::test]
    async fn an_audit_append_waiting_on_its_lock_leaves_the_worker_free() {
        let dir = tmpdir();
        let audit = LensAuditLog::open(dir.path());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        let held = audit.clone();
        // An OS thread, so the verdict and the release never need the worker.
        let holder = std::thread::spawn(move || {
            let _guard = held.last_hash.lock().expect("audit lock");
            locked_tx.send(()).expect("test gone");
            ran_rx.recv_timeout(shux_testkit::BUDGET).is_ok()
        });
        locked_rx.recv().expect("holder never locked");

        let writer = audit.clone();
        let append = tokio::spawn(async move {
            writer
                .append(json!({"ts": iso_now(), "caller": "uds", "method": "scratch.create"}))
                .await;
        });
        tokio::spawn(async move {
            let _ = ran_tx.send(());
        });
        let worker_was_free = tokio::task::spawn_blocking(move || holder.join())
            .await
            .expect("join task")
            .expect("holder panicked");
        append.await.expect("append task");
        assert!(
            worker_was_free,
            "an append blocked on the audit lock held the only async worker"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn audit_concurrent_appends_never_fork_the_chain() {
        let dir = tmpdir();
        let audit = LensAuditLog::open(dir.path());
        let mut handles = Vec::new();
        for i in 0..24 {
            let a = audit.clone();
            handles.push(tokio::task::spawn_blocking(move || {
                a.append_blocking(
                    json!({"ts": iso_now(), "caller": "uds", "method": "scratch.create", "n": i}),
                );
            }));
        }
        for h in handles {
            h.await.expect("append task");
        }
        let n = verify_chain(&dir.path().join("lens-audit.ndjson"))
            .expect("chain intact under concurrency");
        assert_eq!(n, 24, "every append landed exactly once");
    }

    /// Append entries with a fat padding field until the live file exceeds
    /// the rotation cap and one more append triggers the rotation.
    fn fill_one_rotation(audit: &LensAuditLog, live: &Path, tag: &str) {
        let pad = "x".repeat(16 * 1024);
        let mut i = 0usize;
        while std::fs::metadata(live).map(|m| m.len()).unwrap_or(0) <= AUDIT_ROTATE_AT_BYTES {
            audit.append_blocking(json!({
                "ts": iso_now(), "caller": "uds", "method": "scratch.create",
                "tag": tag, "n": i, "pad": pad,
            }));
            i += 1;
        }
        // One more append rotates (the size check runs BEFORE the write).
        audit.append_blocking(json!({
            "ts": iso_now(), "caller": "uds", "method": "scratch.create",
            "tag": tag, "n": i, "pad": pad,
        }));
    }

    #[test]
    fn audit_rotation_carries_the_chain_across_files() {
        let dir = tmpdir();
        let path = dir.path().join("lens-audit.ndjson");
        let audit = LensAuditLog::open(dir.path());

        // Two full rotations of REAL entries → .2, .1, live all chained.
        fill_one_rotation(&audit, &path, "gen1");
        assert!(path.with_extension("ndjson.1").exists(), "first rotation");
        fill_one_rotation(&audit, &path, "gen2");
        assert!(
            path.with_extension("ndjson.2").exists(),
            "second rotation shifted .1 → .2"
        );

        // The live file opens with the rotation header, chained off the
        // rotated-out file's final hash (NOT genesis — codex round-2 minor).
        let live_text = std::fs::read_to_string(&path).unwrap();
        let first: serde_json::Value =
            serde_json::from_str(live_text.lines().next().unwrap()).unwrap();
        assert_eq!(first["method"], "audit.rotate", "rotation header first");
        assert!(first["predecessor"].as_str().unwrap().contains("ndjson.1"));
        assert_ne!(
            first["prev_hash"], GENESIS_HASH,
            "chain carries across the boundary instead of restarting"
        );

        // The whole set verifies as ONE chain.
        let total = verify_chain_set(&path).expect("cross-file chain verifies");
        assert!(total > 0);

        // Reordering rotated files (swap .1 and .2) breaks the walk.
        let f1 = path.with_extension("ndjson.1");
        let f2 = path.with_extension("ndjson.2");
        let (b1, b2) = (std::fs::read(&f1).unwrap(), std::fs::read(&f2).unwrap());
        std::fs::write(&f1, &b2).unwrap();
        std::fs::write(&f2, &b1).unwrap();
        assert!(
            verify_chain_set(&path).is_err(),
            "reordered rotation files must fail set verification"
        );
        std::fs::write(&f1, &b1).unwrap();
        std::fs::write(&f2, &b2).unwrap();
        assert!(verify_chain_set(&path).is_ok(), "restored set verifies");

        // Deleting an INTERIOR rotated file (.1 — between .2 and live)
        // breaks the walk: the live file's anchor no longer matches .2's
        // final hash.
        std::fs::remove_file(&f1).unwrap();
        assert!(
            verify_chain_set(&path).is_err(),
            "deleted interior rotation file must fail set verification"
        );
    }

    // ── rotated-file verification guard (round 4) ───────────────────────

    #[test]
    fn verify_chain_rejects_direct_rotated_file_arguments() {
        let dir = tmpdir();
        let path = dir.path().join("lens-audit.ndjson");
        let audit = LensAuditLog::open(dir.path());
        fill_one_rotation(&audit, &path, "gen1");
        let rotated = path.with_extension("ndjson.1");
        assert!(rotated.exists(), "rotation happened");

        // Direct rotated-file verification is rejected — handed the .1
        // path, the set resolution would derive `….ndjson.1.N` siblings
        // and TrustedStart would self-justify the continuation header
        // even with a tampered/absent predecessor (codex round-4 minor).
        let err = verify_chain(&rotated).expect_err("rotated file must be rejected");
        assert!(err.contains("rotated audit file"), "clear error: {err}");
        let err = verify_chain_set(&rotated).expect_err("set walk rejects it too");
        assert!(err.contains("rotated audit file"), "clear error: {err}");

        // The right entrypoint still works: the LIVE path verifies the set.
        assert!(
            verify_chain_set(&path).is_ok(),
            "live-path set walk is the API"
        );
    }

    // ── reap claim dedup (N6) ───────────────────────────────────────────

    #[test]
    fn claim_is_exactly_once() {
        let dir = tmpdir();
        let reg = test_registry(dir.path());
        let id = SessionId::new();
        let r = reg.try_reserve().expect("reserve");
        r.commit(id, dummy_state(999));

        let first = reg.claim(&id);
        assert!(first.is_some(), "first claimant owns the reap");
        assert!(reg.claim(&id).is_none(), "second claimant backs off");
        // The claimed row is still registered (and persisted) until remove.
        assert!(reg.ids().contains(&id));
        reg.remove(&id);
        assert!(!reg.ids().contains(&id));
        assert!(reg.claim(&id).is_none(), "removed row cannot be claimed");
    }
}

#[cfg(test)]
mod production_route_tests {
    use super::*;
    use crate::rpc::test_harness::{
        RpcHarness, count_procs_containing, dispatch_err, dispatch_ok, graph_scratch_sessions,
        kill_scratch_and_wait,
    };

    /// LENS-R-043 atomicity through the PRODUCTION lens.run route (P5
    /// round-1 codex B1): with 15/16 slots occupied, two CONCURRENT
    /// lens.run calls race for the last slot — exactly one may win,
    /// deterministically (the check-and-reserve is one critical section;
    /// no sleeps, no retries).
    #[tokio::test]
    async fn production_lens_run_quota_is_atomic_under_concurrent_calls() {
        let harness = RpcHarness::new();
        harness
            .scratch_registry
            .test_occupy(crate::lens_scratch::SCRATCH_QUOTA - 1);

        let params = serde_json::json!({"argv": ["sleep", "30"], "cols": 80, "rows": 24});
        let (a, b) = tokio::join!(
            harness.router.dispatch("lens.run", Some(params.clone())),
            harness.router.dispatch("lens.run", Some(params.clone())),
        );
        let ok_count = [a.is_ok(), b.is_ok()].iter().filter(|&&x| x).count();
        assert_eq!(ok_count, 1, "exactly one racer wins the 16th slot");
        let (winner, loser_err) = match (a, b) {
            (Ok(w), Err(e)) | (Err(e), Ok(w)) => (w, e),
            _ => unreachable!("asserted exactly-one above"),
        };
        assert_eq!(
            loser_err.code,
            shux_rpc::ErrorCode::ResourceExhausted.code(),
            "loser gets RESOURCE_EXHAUSTED (-32012)"
        );

        // A third call while full is also rejected.
        let third = dispatch_err(&harness.router, "lens.run", params.clone()).await;
        assert_eq!(third.code, shux_rpc::ErrorCode::ResourceExhausted.code());

        // Cleanup: kill the winner; its freed slot admits a new run.
        let sid = winner["session_id"].as_str().unwrap().to_string();
        kill_scratch_and_wait(&harness, &sid).await;
        let retry = dispatch_ok(&harness.router, "lens.run", params).await;
        let sid = retry["session_id"].as_str().unwrap().to_string();
        kill_scratch_and_wait(&harness, &sid).await;

        harness.stop().await;
    }

    /// Every lens.run failure path releases its quota reservation (codex
    /// B1's rollback requirement): a SPAWN_FAILED at 15/16 must leave the
    /// 16th slot reusable.
    #[tokio::test]
    async fn production_lens_run_failed_spawn_releases_its_reservation() {
        let harness = RpcHarness::new();
        harness
            .scratch_registry
            .test_occupy(crate::lens_scratch::SCRATCH_QUOTA - 1);

        let bad = dispatch_err(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["/nonexistent-lens-p5-binary"]}),
        )
        .await;
        assert_eq!(bad.code, shux_rpc::ErrorCode::SpawnFailed.code());
        assert_eq!(
            harness.scratch_registry.test_total(),
            crate::lens_scratch::SCRATCH_QUOTA - 1,
            "failed spawn released its reservation"
        );

        // The freed slot admits a real run.
        let ok = dispatch_ok(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep", "30"]}),
        )
        .await;
        let sid = ok["session_id"].as_str().unwrap().to_string();
        kill_scratch_and_wait(&harness, &sid).await;

        harness.stop().await;
    }

    /// LENS-R-040 bounds are validated on the FULL u64 before any
    /// narrowing cast (P5 round-1 codex M3): raw RPC shapes that would
    /// wrap through `as u16`/`as u32` into legal-looking values must be
    /// INVALID_PARAMS. (Unit twins live in crate::lens_scratch::tests; these are
    /// the raw-RPC-shape halves through the production router.)
    #[tokio::test]
    async fn production_lens_run_rejects_wrapping_params_before_cast() {
        let harness = RpcHarness::new();

        // 66000 wraps to 464 through `as u16` — inside [20,500].
        let err = dispatch_err(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep"], "cols": 66000}),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::InvalidParams.code());

        // 2^32 + 1 wraps to 1 through `as u32` — inside [0, 300000].
        let err = dispatch_err(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep"], "post_exit_ttl_ms": 4_294_967_297u64}),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::InvalidParams.code());

        // PR #92 codex P2 + greptile P1 (raw RPC shapes): non-string argv
        // elements / env values must be rejected, never silently dropped
        // into a DIFFERENT command or environment.
        let err = dispatch_err(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sh", null, "-c", "echo pwned"]}),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::InvalidParams.code());
        let err = dispatch_err(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep", "30"], "env": {"K": 42}}),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::InvalidParams.code());

        // And no scratch leaked from the rejected calls.
        assert_eq!(harness.scratch_registry.test_total(), 0);
        harness.stop().await;
    }

    /// LENS-R-052 caller identity through the production audit path (P5
    /// round-1 claude N3, adjudicated task-local): a lens.run dispatched
    /// inside `shux_rpc::with_caller("plugin:<uuid>", …)` — the exact
    /// wrapper shux-plugin's dispatch path applies — audits
    /// `caller: plugin:<uuid>`; a plain dispatch (the UDS server shape)
    /// audits the `"uds"` default. (The wrapper's plugin-side half is
    /// pinned in shux-plugin's `dispatch_plugin_frame_scopes_caller_identity`.)
    #[tokio::test]
    async fn production_lens_audit_caller_identity() {
        let harness = RpcHarness::new();
        let params = serde_json::json!({"argv": ["sleep", "30"]});

        // UDS shape: no scope.
        let uds_run = dispatch_ok(&harness.router, "lens.run", params.clone()).await;
        let uds_sid = uds_run["session_id"].as_str().unwrap().to_string();

        // Plugin shape: the same scope wrapper dispatch_plugin_frame uses.
        let plugin_run = shux_rpc::with_caller(
            "plugin:test-uuid-1234".to_string(),
            harness.router.dispatch("lens.run", Some(params)),
        )
        .await
        .unwrap();
        let plugin_sid = plugin_run["session_id"].as_str().unwrap().to_string();

        let audit_path = harness._scratch_dir.path().join("lens-audit.ndjson");
        let text = std::fs::read_to_string(&audit_path).expect("audit log written");
        let creates: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .filter(|e| e["method"] == "scratch.create")
            .collect();
        assert_eq!(creates.len(), 2, "one create entry per run:\n{text}");
        let caller_for = |sid: &str| {
            creates
                .iter()
                .find(|e| e["session_id"] == sid)
                .unwrap_or_else(|| panic!("no create entry for {sid}"))["caller"]
                .clone()
        };
        assert_eq!(caller_for(&uds_sid), "uds", "UDS path defaults");
        assert_eq!(
            caller_for(&plugin_sid),
            "plugin:test-uuid-1234",
            "plugin-scoped dispatch carries the identity"
        );
        // The chain survives mixed-caller appends.
        crate::lens_scratch::verify_chain(&audit_path).expect("audit chain verifies");

        kill_scratch_and_wait(&harness, &uds_sid).await;
        kill_scratch_and_wait(&harness, &plugin_sid).await;
        harness.stop().await;
    }

    /// P5 round-2 codex N1 (≡ claude round-2 major): the shux-rpc server
    /// drops in-flight handler futures on client disconnect; a drop between
    /// graph-session creation and registry commit used to leak an
    /// unregistered __scratch session + PTY (visible in session.list as an
    /// ORDINARY session, uncounted by quota, invisible to the restart
    /// registry). The core is now cancellation-shielded (own task, awaited
    /// via JoinHandle): dropping the dispatch future at ANY interior point
    /// lets the composite complete, after which the reaper owns the
    /// scratch. Drives BOTH interior pause points deterministically.
    #[tokio::test]
    async fn production_lens_run_dropped_mid_core_leaves_no_orphan() {
        let harness = RpcHarness::new();
        let sleep_tag = format!("28{:03}", std::process::id() % 1000);

        for (name, slot) in [
            (
                "after session create",
                &crate::lens_scratch::test_hooks::PAUSE_AFTER_CREATE,
            ),
            (
                "before registry commit",
                &crate::lens_scratch::test_hooks::PAUSE_BEFORE_COMMIT,
            ),
        ] {
            let pause = crate::lens_scratch::test_hooks::Pause::arm(slot);
            let params = serde_json::json!({"argv": ["sleep", sleep_tag]});
            let router = harness.router.clone();
            let dispatch =
                tokio::spawn(async move { router.dispatch("lens.run", Some(params)).await });

            // Wait until the core is INSIDE the window, then drop the
            // dispatch future — the exact client-disconnect shape.
            tokio::time::timeout(shux_testkit::BUDGET, pause.reached.notified())
                .await
                .unwrap_or_else(|_| panic!("core never reached the pause ({name})"));
            dispatch.abort();
            let aborted = dispatch.await;
            assert!(aborted.is_err(), "dispatch future dropped ({name})");

            // Release the shielded core: it must COMPLETE the composite.
            pause.release.notify_one();
            *slot.lock().unwrap() = None;

            // Wait for the COMMITTED row (ids() counts rows only — the
            // in-flight reservation itself already counts toward
            // test_total, which would pass before the commit happened).
            let what = format!("the core to commit the scratch after the drop ({name})");
            shux_testkit::wait_until_async(&what, || async {
                harness.scratch_registry.ids().len() == 1
            })
            .await;

            // No phantom: every __scratch session in the graph is ALSO in
            // the registry (claude round-2: a leaked one would show in
            // session.list as an ordinary session, outside registry.ids()).
            let in_graph = graph_scratch_sessions(&harness);
            assert_eq!(
                in_graph.len(),
                1,
                "exactly one scratch in the graph ({name})"
            );
            let ids = harness.scratch_registry.ids();
            assert!(
                in_graph.iter().all(|sid| ids.contains(sid)),
                "every graph scratch is registry-owned — no phantom ({name})"
            );

            // The reaper owns it from commit: explicit kill cleans up fully.
            kill_scratch_and_wait(&harness, &in_graph[0].to_string()).await;
            assert!(
                graph_scratch_sessions(&harness).is_empty(),
                "no scratch left in the graph ({name})"
            );
            assert_eq!(
                harness.scratch_registry.test_total(),
                0,
                "quota slot free ({name})"
            );
            let what = format!("the scratch process to be gone ({name})");
            shux_testkit::wait_until_async(&what, || async {
                count_procs_containing(&format!("sleep {sleep_tag}")) == 0
            })
            .await;
        }

        harness.stop().await;
    }

    /// P5 round-2 codex N3 at the caller level: when group death cannot be
    /// confirmed, the registry row must SURVIVE (startup reap owns the
    /// retry) and no reap may be audited — removing the row on an
    /// unconfirmed kill would resurrect the B3 orphan window.
    #[tokio::test]
    async fn production_unconfirmed_kill_preserves_registry_row() {
        use std::sync::atomic::Ordering;
        let harness = RpcHarness::new();
        // A duration nobody else uses, for the same reason
        // `production_lens_run_dropped_mid_core_leaves_no_orphan` does it:
        // the wait at the end of this test greps the MACHINE-WIDE process
        // table. `sleep 30` was the literal needle, and `shux-plugin`'s
        // handshake-timeout test spawns exactly `sleep 30` — so this test
        // could sit out its whole budget watching a different crate's
        // process, and conclude nothing about its own.
        // The marker goes in argv[0], NOT in the duration. Encoding uniqueness
        // as `sleep 29456` would make every leaked marker process outlive the
        // run by eight hours; the point of a unique needle is to stop reading
        // other people's processes, not to create longer-lived ones.
        let marker = format!("shuxlens-unconfirmed-{}", std::process::id());
        let run = dispatch_ok(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sh", "-c", format!("exec -a {marker} sleep 30")]}),
        )
        .await;
        let sid_str = run["session_id"].as_str().unwrap().to_string();
        let sid: shux_core::model::SessionId = sid_str.parse().unwrap();

        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let _ = dispatch_ok(
            &harness.router,
            "session.kill",
            serde_json::json!({"id": sid_str}),
        )
        .await;
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);

        assert!(
            harness.scratch_registry.ids().contains(&sid),
            "registry row must survive an unconfirmed kill"
        );
        let audit_path = harness._scratch_dir.path().join("lens-audit.ndjson");
        let text = std::fs::read_to_string(&audit_path).unwrap_or_default();
        let reaped = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .any(|e| e["method"] == "scratch.reap" && e["session_id"] == sid_str.as_str());
        assert!(!reaped, "no reap may be audited for an unconfirmed kill");

        // session.kill's own pane teardown killed the real process anyway
        // (the forced flag only faked the lens sequence) — wait it out so
        // the leak guard stays clean; the surviving row simply ages out
        // with the harness tempdir, exactly like a crash-preserved row.
        shux_testkit::wait_until_async("the scratch process to be gone", || async {
            count_procs_containing(&marker) == 0
        })
        .await;
        harness.stop().await;
    }

    /// P5 round-4 codex — N3 at the DAEMON-LIFECYCLE level: startup_reap's
    /// re-persisted unresolved rows used to be clobbered by the fresh
    /// daemon's very first normal persist (which rewrites the file from
    /// its empty in-memory rows). The daemon now SEEDS its live registry
    /// with them: they survive normal persists, count toward quota, and a
    /// short-deadline standard reaper retries the kill — with row removal
    /// still conditional on confirmed death.
    #[tokio::test]
    async fn production_seeded_unresolved_rows_survive_persists_and_get_retried() {
        use std::sync::atomic::Ordering;
        let harness = RpcHarness::new();
        let dir = harness._scratch_dir.path().to_path_buf();
        let reg_path = dir.join("scratch-registry.json");

        // A real orphaned group from a "previous daemon": leader exits,
        // the sleep survives IN the group, reparented away from us (so a
        // later kill leaves no zombie for the death probe to trip on).
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 300 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn orphan group");
        let pgid = child.id();
        let _ = child.wait(); // reap the leader; the sleep keeps the group alive

        // The previous daemon's registry row (raw on-disk schema;
        // start_time 0 = liveness-only fallback).
        let seeded_sid = shux_core::model::SessionId::new().to_string();
        std::fs::write(
            &reg_path,
            serde_json::to_vec_pretty(&serde_json::json!([{
                "session_id": seeded_sid,
                "pgid": pgid,
                "start_time": 1, // the gone leader's token: any but 0
                "created_at": 1,
                "max_runtime_deadline": 2,
            }]))
            .unwrap(),
        )
        .unwrap();

        // Startup reap under the forced-unconfirmed flag: the row comes
        // back unresolved (and stays on disk).
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
        assert_eq!(killed, 0);
        assert_eq!(unresolved.len(), 1, "row returned for seeding");

        // Seed the LIVE registry. Its reaper's retry is due at once but held
        // at the pause until the survive-a-normal-persist window is observed.
        let reap = crate::lens_scratch::test_hooks::Pause::arm(
            &crate::lens_scratch::test_hooks::PAUSE_BEFORE_REAP,
        );
        harness
            .scratch_registry
            .seed_unresolved(
                unresolved,
                &harness.graph,
                &harness.io,
                &harness.bus,
                Duration::ZERO,
            )
            .await;
        assert_eq!(
            harness.scratch_registry.test_total(),
            1,
            "seeded row counts toward the quota"
        );

        // A NORMAL scratch triggers a normal persist — the round-4 bug
        // was exactly here: the rewrite used to drop the seeded row.
        let run = dispatch_ok(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep", "30"]}),
        )
        .await;
        let normal_sid = run["session_id"].as_str().unwrap().to_string();
        let text = std::fs::read_to_string(&reg_path).expect("registry persisted");
        assert!(
            text.contains(&seeded_sid),
            "seeded row SURVIVES the normal persist:\n{text}"
        );
        assert!(text.contains(&normal_sid), "normal row persisted too");

        // The retry then confirms death, removes the row, and audits
        // reason=registry.
        reap.release.notify_one();
        *crate::lens_scratch::test_hooks::PAUSE_BEFORE_REAP
            .lock()
            .unwrap() = None;
        shux_testkit::wait_until_async(
            "the running daemon's retry to reap the seeded row",
            || async {
                !std::fs::read_to_string(&reg_path)
                    .map(|t| t.contains(&seeded_sid))
                    .unwrap_or(false)
            },
        )
        .await;
        let audit_text = std::fs::read_to_string(dir.join("lens-audit.ndjson")).unwrap_or_default();
        assert!(
            audit_text
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .any(|e| e["method"] == "scratch.reap"
                    && e["reason"] == "registry"
                    && e["session_id"] == seeded_sid.as_str()),
            "the completed retry audits reason=registry"
        );

        kill_scratch_and_wait(&harness, &normal_sid).await;
        harness.stop().await;
    }

    /// P5 round-5 codex — the LAST clobber branch: a recovered row whose
    /// session_id does not parse could never enter inner.rows, so the next
    /// normal persist rewrote the file without it. The kill only needs the
    /// PGID: seed retries it inline; an unconfirmed kill parks the row on
    /// the OPAQUE list that every persist serializes alongside inner.rows,
    /// and the next startup reap resolves it (audited with the raw id).
    #[tokio::test]
    async fn production_opaque_malformed_id_rows_survive_persists_and_resolve() {
        use std::sync::atomic::Ordering;
        let harness = RpcHarness::new();
        let dir = harness._scratch_dir.path().to_path_buf();
        let reg_path = dir.join("scratch-registry.json");

        // A real orphaned group from a "previous daemon" (leader exits;
        // the sleep keeps the group alive, reparented away from us so a
        // later kill leaves no zombie for the death probe).
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 300 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn orphan group");
        let pgid = child.id();
        let _ = child.wait();

        // Well-formed row, NON-UUID session id.
        let raw_id = "not-a-uuid-scratch-row";
        std::fs::write(
            &reg_path,
            serde_json::to_vec_pretty(&serde_json::json!([{
                "session_id": raw_id,
                "pgid": pgid,
                "start_time": 1, // the gone leader's token: any but 0
                "created_at": 1,
                "max_runtime_deadline": 2,
            }]))
            .unwrap(),
        )
        .unwrap();

        // Forced-unconfirmed startup + seed: the inline kill is
        // unconfirmed too, so the row parks on the opaque list.
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        assert_eq!((killed, unresolved.len()), (0, 1));
        harness
            .scratch_registry
            .seed_unresolved(
                unresolved,
                &harness.graph,
                &harness.io,
                &harness.bus,
                Duration::from_secs(3),
            )
            .await;
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
        assert_eq!(
            harness.scratch_registry.test_total(),
            1,
            "opaque row counts toward the quota"
        );

        // A NORMAL lens.run triggers a normal persist — the round-5 bug
        // was exactly here: the rewrite dropped the opaque row.
        let run = dispatch_ok(
            &harness.router,
            "lens.run",
            serde_json::json!({"argv": ["sleep", "30"]}),
        )
        .await;
        let normal_sid = run["session_id"].as_str().unwrap().to_string();
        let text = std::fs::read_to_string(&reg_path).expect("registry persisted");
        assert!(
            text.contains(raw_id),
            "opaque malformed-id row SURVIVES the normal persist:\n{text}"
        );
        assert!(text.contains(&normal_sid), "normal row persisted too");

        // Clear the normal scratch, then the "next startup" resolves the
        // opaque row for real: kill confirmed, row gone, audited with the
        // RAW id.
        kill_scratch_and_wait(&harness, &normal_sid).await;
        let text = std::fs::read_to_string(&reg_path).expect("opaque row still persisted");
        assert!(
            text.contains(raw_id),
            "opaque row survives the normal scratch's removal persist too"
        );
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        assert_eq!(killed, 1, "the next startup confirms the kill");
        assert!(unresolved.is_empty());
        assert!(!reg_path.exists(), "registry cleared once resolved");
        let audit_text = std::fs::read_to_string(dir.join("lens-audit.ndjson")).unwrap_or_default();
        assert!(
            audit_text
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .any(|e| e["method"] == "scratch.reap"
                    && e["reason"] == "registry"
                    && e["session_id"] == raw_id
                    && e["killed"] == true),
            "the resolution is audited with the raw id:\n{audit_text}"
        );

        harness.stop().await;
    }

    /// P5 round-6 codex — durable confirmed-drop: startup_reap re-persists
    /// an unresolved row BEFORE returning it for seeding; when the seed's
    /// inline kill then CONFIRMS death, the audit-and-return used to leave
    /// the resolved row on disk until some unrelated later persist — a
    /// daemon restart in that window reprocessed it and duplicated the
    /// registry reap audit. The confirmed arm now persists immediately.
    #[tokio::test]
    async fn production_confirmed_opaque_resolution_is_durably_dropped() {
        use std::sync::atomic::Ordering;
        let harness = RpcHarness::new();
        let dir = harness._scratch_dir.path().to_path_buf();
        let reg_path = dir.join("scratch-registry.json");

        // Real orphaned group whose kill WILL confirm once unforced.
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 300 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn orphan group");
        let pgid = child.id();
        let _ = child.wait();

        let raw_id = "not-a-uuid-durable-drop";
        std::fs::write(
            &reg_path,
            serde_json::to_vec_pretty(&serde_json::json!([{
                "session_id": raw_id,
                "pgid": pgid,
                "start_time": 1, // the gone leader's token: any but 0
                "created_at": 1,
                "max_runtime_deadline": 2,
            }]))
            .unwrap(),
        )
        .unwrap();

        // Forced-unconfirmed startup: the row comes back unresolved AND
        // stays re-persisted on disk — the round-6 window's precondition.
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
        assert_eq!((killed, unresolved.len()), (0, 1));
        assert!(
            std::fs::read_to_string(&reg_path).unwrap().contains(raw_id),
            "precondition: startup left the unresolved row persisted"
        );

        // Seed with the flag CLEARED: the inline kill confirms death.
        harness
            .scratch_registry
            .seed_unresolved(
                unresolved,
                &harness.graph,
                &harness.io,
                &harness.bus,
                Duration::from_secs(3),
            )
            .await;

        // IMMEDIATELY (before any other activity): the drop is durable —
        // the resolved row is gone from disk (file removed: it was the
        // only row), and the quota slot is free.
        assert!(
            !std::fs::read_to_string(&reg_path)
                .map(|t| t.contains(raw_id))
                .unwrap_or(false),
            "confirmed-dead row must leave the disk immediately"
        );
        assert_eq!(harness.scratch_registry.test_total(), 0, "quota slot free");
        let audit_path = dir.join("lens-audit.ndjson");
        let count_reaps = || {
            std::fs::read_to_string(&audit_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|e| e["method"] == "scratch.reap" && e["session_id"] == raw_id)
                .count()
        };
        assert_eq!(count_reaps(), 1, "exactly one reap audit after resolution");

        // Simulated restart: nothing left to reprocess, no duplicate audit.
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        assert_eq!((killed, unresolved.len()), (0, 0), "nothing to reprocess");
        assert_eq!(count_reaps(), 1, "no duplicate reap audit after restart");

        harness.stop().await;
    }

    /// P5 round-7 codex — the multi-row clobber: seed_unresolved processed
    /// rows sequentially, so rows not yet reached existed ONLY on disk; an
    /// early opaque row confirming dead triggered a persist that rewrote
    /// the file from memory and dropped the unseeded later rows. The
    /// two-pass restructure parks EVERY row in memory first (pass 1), so
    /// every pass-2 persist reflects all still-unresolved siblings.
    /// An opaque row resolves during seeding, an opaque sibling survives
    /// until restart, and a parseable sibling resolves through its reaper.
    #[tokio::test]
    async fn production_multi_row_seed_never_clobbers_unprocessed_siblings() {
        use std::sync::atomic::Ordering;
        let harness = RpcHarness::new();
        let dir = harness._scratch_dir.path().to_path_buf();
        let reg_path = dir.join("scratch-registry.json");

        // Own the children so each scenario can wait for its group to be
        // reaped. An orphan's parent can miss the production kill deadline.
        let spawn_group = || {
            tokio::process::Command::new("sleep")
                .arg("300")
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .expect("spawn group leader")
        };
        let (mut a, mut b, mut c) = (spawn_group(), spawn_group(), spawn_group());
        let pgid_a = a.id().expect("group A");
        let pgid_b = b.id().expect("group B");
        let pgid_c = c.id().expect("group C");

        let raw_a = "not-a-uuid-A";
        let raw_b = "not-a-uuid-B";
        let uuid_c = shux_core::model::SessionId::new().to_string();
        let row = |sid: &str, pgid: u32| {
            let start_time = crate::lens_scratch::process_start_token(pgid).expect("group token");
            serde_json::json!({
                "session_id": sid, "pgid": pgid, "start_time": start_time,
                "created_at": 1, "max_runtime_deadline": 2,
            })
        };
        std::fs::write(
            &reg_path,
            serde_json::to_vec_pretty(&serde_json::json!([
                row(raw_a, pgid_a),
                row(raw_b, pgid_b),
                row(&uuid_c, pgid_c),
            ]))
            .unwrap(),
        )
        .unwrap();

        // Forced-unconfirmed startup: all three come back unresolved.
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(true, Ordering::SeqCst);
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        crate::lens_scratch::TEST_FORCE_UNCONFIRMED_KILL.store(false, Ordering::SeqCst);
        assert_eq!((killed, unresolved.len()), (0, 3));

        a.kill().await.expect("stop and reap A before seeding");
        // Only B stays stubborn during the seed.
        *crate::lens_scratch::TEST_FORCE_UNCONFIRMED_PGID
            .lock()
            .unwrap() = Some(pgid_b);
        // C's reaper is due at once but held until its sibling checks ran.
        let reap = crate::lens_scratch::test_hooks::Pause::arm(
            &crate::lens_scratch::test_hooks::PAUSE_BEFORE_REAP,
        );
        harness
            .scratch_registry
            .seed_unresolved(
                unresolved,
                &harness.graph,
                &harness.io,
                &harness.bus,
                Duration::ZERO,
            )
            .await;
        *crate::lens_scratch::TEST_FORCE_UNCONFIRMED_PGID
            .lock()
            .unwrap() = None;

        // THE WINDOW: A's confirmed resolution persisted mid-seed. The
        // file must still contain BOTH unresolved siblings — the round-7
        // bug dropped whichever rows the sequential loop hadn't reached.
        let text = std::fs::read_to_string(&reg_path).expect("registry persisted");
        assert!(!text.contains(raw_a), "A resolved and durably dropped");
        assert!(
            text.contains(raw_b),
            "B (unconfirmed) survives A's persist:\n{text}"
        );
        assert!(
            text.contains(&uuid_c),
            "C (unseeded sibling) survives A's persist:\n{text}"
        );
        let audit_path = dir.join("lens-audit.ndjson");
        let count_reaps = |sid: &str| {
            std::fs::read_to_string(&audit_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|e| e["method"] == "scratch.reap" && e["session_id"] == sid)
                .count()
        };
        assert_eq!(count_reaps(raw_a), 1, "A audited exactly once");
        assert_eq!(count_reaps(raw_b), 0, "B not audited while unresolved");

        // C's reaper confirms and removes its row.
        c.kill().await.expect("stop and reap C before its reaper");
        reap.release.notify_one();
        *crate::lens_scratch::test_hooks::PAUSE_BEFORE_REAP
            .lock()
            .unwrap() = None;
        let text = shux_testkit::wait_for_async("C's seeded reaper to resolve it", || async {
            let text = std::fs::read_to_string(&reg_path).unwrap_or_default();
            (!text.contains(&uuid_c)).then_some(text)
        })
        .await;
        assert!(text.contains(raw_b), "B still persisted after C's removal");
        assert_eq!(count_reaps(&uuid_c), 1, "C audited exactly once");

        // Restart clears B's persisted row once its group is known dead.
        b.kill().await.expect("stop and reap B before restart");
        let (killed, unresolved) =
            crate::lens_scratch::ScratchRegistry::startup_reap(&dir, &harness.lens_audit).await;
        assert_eq!((killed, unresolved.len()), (0, 0), "B resolved on restart");
        assert!(
            !reg_path.exists(),
            "registry cleared once every row resolved"
        );
        assert_eq!(count_reaps(raw_a), 1, "no duplicate audit for A");
        assert_eq!(count_reaps(raw_b), 1, "B audited exactly once");
        assert_eq!(count_reaps(&uuid_c), 1, "no duplicate audit for C");

        harness.stop().await;
    }

    /// LENS-R-042 at `max_runtime`: shux ends a group that outlives the
    /// SIGTERM grace with SIGKILL, and removes the registry row only once the
    /// group is dead. The reaper is held at its fired deadline until the
    /// workload ignores SIGTERM, so it ends by SIGKILL however it is
    /// scheduled. SIGTERM going first is `PtyHandle::end_group`'s contract.
    #[tokio::test]
    async fn production_max_runtime_reap_holds_its_row_until_the_group_is_dead() {
        let harness = RpcHarness::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let tag = format!("shuxlensreap{}", PaneId::new().to_string().replace('-', ""));
        let ready = dir.path().join("ready");
        // Ignored before `ready` exists, by the loop's children too.
        let script = format!(
            "TAG={tag}; trap '' TERM; : > {r}; while :; do sleep 0.2; done",
            r = ready.display(),
        );
        let pause = test_hooks::Pause::arm(&test_hooks::PAUSE_BEFORE_REAP);
        let run = dispatch_ok(
            &harness.router,
            "lens.run",
            json!({"argv": ["sh", "-c", script], "max_runtime_ms": MIN_MAX_RUNTIME_MS}),
        )
        .await;
        let sid: SessionId = run["session_id"].as_str().unwrap().parse().unwrap();
        let pane = run["pane_id"].as_str().expect("pane_id").to_string();

        tokio::time::timeout(shux_testkit::BUDGET, pause.reached.notified())
            .await
            .expect("the max_runtime deadline fires");
        shux_testkit::wait_until_async("the workload to ignore SIGTERM", || async {
            ready.exists()
        })
        .await;
        assert!(count_procs_containing(&tag) >= 1, "the workload runs");
        assert!(
            harness.scratch_registry.ids().contains(&sid),
            "the row is present before the reap"
        );

        // Read the row, THEN count: a row read as gone with the group alive
        // afterwards was removed while the group lived.
        let row_outlives_group = || {
            let row = harness.scratch_registry.ids().contains(&sid);
            let alive = count_procs_containing(&tag);
            assert!(
                row || alive == 0,
                "the row went while {alive} process(es) of the group ran"
            );
            row
        };
        *test_hooks::PAUSE_BEFORE_REAP.lock().unwrap() = None;
        pause.release.notify_one();

        shux_testkit::wait_until_async("the row to go", || async { !row_outlives_group() }).await;
        assert_eq!(count_procs_containing(&tag), 0, "the group is dead");
        let exits: Vec<_> = harness
            .bus
            .history_filtered(usize::MAX, &["pane.exited".to_string()])
            .into_iter()
            .filter_map(|e| match e.data {
                shux_core::event::EventData::PaneExited {
                    pane_id,
                    exit_status: Some(_),
                    signal,
                    by_shux,
                    ..
                } if pane_id.to_string() == pane => Some((signal, by_shux)),
                _ => None,
            })
            .collect();
        assert_eq!(
            exits,
            [(Some(nix::libc::SIGKILL), true)],
            "a group ignoring SIGTERM is ended by shux's SIGKILL"
        );
        assert!(
            graph_scratch_sessions(&harness).is_empty(),
            "the scratch session is reaped"
        );
        let audit = std::fs::read_to_string(harness._scratch_dir.path().join("lens-audit.ndjson"))
            .expect("audit log");
        assert!(
            audit
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .any(|e| e["method"] == "scratch.reap"
                    && e["reason"] == "max_runtime"
                    && e["session_id"] == sid.to_string().as_str()),
            "reap audited as max_runtime: {audit}"
        );
        harness.stop().await;
    }
}
