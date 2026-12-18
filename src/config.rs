//! Pi-compatible configuration paths and durable small-file writes.
//!
//! The application keeps its state under `~/.goshcoder/agent` by default.
//! These helpers preserve the previous path layout so existing credentials,
//! sessions, prompt templates, and integration settings remain discoverable
//! while their Rust readers are migrated.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};

pub const DIR_NAME: &str = ".goshcoder";
pub const ENV_AGENT_DIR: &str = "GOSHCODER_AGENT_DIR";
/// Directory under the agent root holding per-workspace planner state.
pub const PLANNER_DIR_NAME: &str = "planner";
const MAX_DEFAULT_MODEL_BYTES: usize = 4096;
const MAX_PLANNER_LABEL_CHARS: usize = 40;
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Expands only a leading `~`, `~/`, or `~\`. User-name expansion is
/// intentionally unsupported, matching the previous implementation.
pub fn expand_tilde(path: impl AsRef<Path>) -> PathBuf {
    expand_tilde_with_home(path.as_ref(), user_home().as_deref())
}

/// Refuses to run when there is nowhere sensible for the agent directory.
///
/// Without `GOSHCODER_AGENT_DIR`, `HOME` or `USERPROFILE`, [`agent_dir`]
/// would be the relative `.goshcoder/agent`, so credentials and session
/// transcripts would land in whatever project the process was started in.
pub fn require_agent_dir() -> Result<PathBuf, String> {
    let override_dir = env::var_os(ENV_AGENT_DIR);
    let home = user_home();
    if !agent_dir_is_anchored(override_dir.as_deref(), home.as_deref()) {
        return Err(format!(
            "cannot locate a home directory for credentials and sessions: set HOME (or {ENV_AGENT_DIR})"
        ));
    }
    Ok(agent_dir_from(override_dir.as_deref(), home.as_deref()))
}

/// Returns the configuration root, respecting `GOSHCODER_AGENT_DIR`.
pub fn agent_dir() -> PathBuf {
    let override_dir = env::var_os(ENV_AGENT_DIR);
    agent_dir_from(override_dir.as_deref(), user_home().as_deref())
}

pub fn auth_path() -> PathBuf {
    agent_dir().join("auth.json")
}

pub fn web_search_path() -> PathBuf {
    agent_dir().join("web-search.json")
}

pub fn omni_route_path() -> PathBuf {
    omni_route_path_in(&agent_dir())
}

/// The OmniRoute configuration inside an explicit agent directory.
pub fn omni_route_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("omniroute.json")
}

/// The projects whose own instructions the user agreed to load (see
/// `resources::ResourcePaths::trust_project`): a JSON array of absolute paths.
pub fn trusted_projects_path() -> PathBuf {
    trusted_projects_path_in(&agent_dir())
}

/// The projects trust list inside an explicit agent directory.
pub fn trusted_projects_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("trusted-projects.json")
}

/// Whether `project_root` is on the trust list. Anything unreadable counts
/// as untrusted, which only ever means fewer resources are loaded.
pub fn is_project_trusted(project_root: &Path) -> bool {
    is_project_trusted_in(&trusted_projects_path(), project_root)
}

/// Adds `project_root` to the trust list, or removes it.
pub fn set_project_trusted(project_root: &Path, trusted: bool) -> io::Result<()> {
    set_project_trusted_in(&trusted_projects_path(), project_root, trusted)
}

pub(crate) fn trust_key_for_path(project_root: &Path) -> String {
    trust_key(project_root)
}

fn trust_key(project_root: &Path) -> String {
    let resolved = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    if let Some(valid_utf8) = resolved.to_str() {
        return valid_utf8.to_owned();
    }
    // R48A-2-07: On Unix, distinct invalid-UTF-8 canonical paths (e.g. `\xFE` vs `\xFF`) MUST NOT
    // collapse onto the same `to_string_lossy()` U+FFFD key. Encode raw OS bytes injectively so
    // non-UTF-8 repository identities remain collision-free while preserving 100% compatibility
    // with valid UTF-8 trust entries.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = resolved.as_os_str().as_bytes();
        let mut out = String::with_capacity("unix-raw-bytes:".len() + bytes.len() * 2);
        out.push_str("unix-raw-bytes:");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
    #[cfg(not(unix))]
    {
        resolved.to_string_lossy().into_owned()
    }
}

fn read_trusted_projects_checked(path: &Path) -> io::Result<Vec<String>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Vec<String>>(&bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn read_trusted_projects(path: &Path) -> Vec<String> {
    read_trusted_projects_checked(path).unwrap_or_default()
}

pub fn is_project_trusted_in(list: &Path, project_root: &Path) -> bool {
    let key = trust_key(project_root);
    is_trust_key_trusted_in(list, &key)
}

/// R49A2-F12: Checks project trust against an immutable startup-frozen trust key without
/// re-canonicalizing a potentially replaced path on disk.
pub(crate) fn is_trust_key_trusted_in(list: &Path, key: &str) -> bool {
    read_trusted_projects(list).iter().any(|k| k == key)
}

/// R42A-2-06: Authoritative disk-trust probe that distinguishes an actual absent/revoked entry
/// (`Ok(false)`) from an unreadable/corrupt trust store (`Err(...)`) so pre-publication I/O
/// failures do not falsely masquerade as a peer revocation during rollback.
pub(crate) fn read_project_trust_checked(list: &Path, project_root: &Path) -> io::Result<bool> {
    let key = trust_key(project_root);
    read_trust_key_checked(list, &key)
}

/// R49A2-F12: Checked on-disk trust read keyed by an immutable startup-frozen trust key.
pub(crate) fn read_trust_key_checked(list: &Path, key: &str) -> io::Result<bool> {
    Ok(read_trusted_projects_checked(list)?
        .iter()
        .any(|k| k == key))
}

/// R49A1-F02: Returns true when `key` was explicitly revoked (via standalone `goshcoder trust off`
/// or interactive `/trust off`) and has not been re-granted since, OR when trust metadata cannot
/// be read cleanly (fail closed for legacy unprovenanced mode fallback!).
pub(crate) fn was_trust_key_revoked_in(list: &Path, key: &str) -> bool {
    match read_trust_publication_meta_checked(list) {
        Ok(Some(meta)) => meta.revoked_keys.contains(key),
        Ok(None) => false,
        Err(_) => true,
    }
}

pub(crate) fn was_project_trust_revoked_in(list: &Path, project_root: &Path) -> bool {
    let key = trust_key(project_root);
    was_trust_key_revoked_in(list, &key)
}

pub fn set_project_trusted_in(list: &Path, project_root: &Path, trusted: bool) -> io::Result<()> {
    let prev = is_project_trusted_in(list, project_root);
    match apply_project_trust_in_checked(list, project_root, trusted, prev).map(|r| r.outcome) {
        Ok(TrustPublishOutcome::Clean) | Ok(TrustPublishOutcome::RevocationDirSyncWarning(_)) => {
            Ok(())
        }
        Ok(TrustPublishOutcome::GrantPublishedRevertFailed {
            dir_err,
            revert_err,
        }) => Err(io::Error::other(format!(
            "trust grant published on disk (parent directory sync failed: {dir_err}) and automatic revert failed ({revert_err}); run `goshcoder untrust` to revoke explicitly"
        ))),
        Err(msg) => Err(io::Error::other(msg)),
    }
}

/// R39-P0-14 + R41A-P0-09 + R42A-2-02: Authoritative report returned by
/// [`apply_project_trust_in_checked`] carrying the pre-publication on-disk trust state AND a
/// unique durable publication write identity (`publish_write_id`) recorded atomically under
/// `lock_trusted_projects_io` so runtime compensation NEVER reverts to a stale cached value or
/// overwrites an independent peer grant+revocation ABA cycle!
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TrustPublishReport {
    pub outcome: TrustPublishOutcome,
    pub prev_disk_trusted: bool,
    pub disk_mutated: bool,
    pub publish_write_id: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TrustPublicationMeta {
    revision: u64,
    write_id: String,
    /// R49A1-F02: Trust keys explicitly revoked via standalone `goshcoder trust off` or
    /// interactive `/trust off` (removed again upon explicit re-grant), ensuring legacy
    /// unprovenanced workspace state never escalates to Full Auto if `.goshcoder/auto.json` is
    /// later removed after revocation!
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    revoked_keys: std::collections::BTreeSet<String>,
}

fn trust_meta_path(list: &Path) -> PathBuf {
    list.with_extension("meta.json")
}

fn read_trust_publication_meta_checked(list: &Path) -> io::Result<Option<TrustPublicationMeta>> {
    match fs::read_to_string(trust_meta_path(list)) {
        Ok(raw) => serde_json::from_str::<TrustPublicationMeta>(&raw)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// R42A-2-02 + R43A-2-01: Atomically advances `trusted-projects.meta.json` STRICTLY BEFORE
/// replacing `trusted-projects.json` (syncing parent directory directly via OS so injected faults
/// targeting `trusted-projects.json` are never consumed prematurely). Because the metadata file
/// advances with a fresh UUID BEFORE `trusted-projects.json` is mutated, no failed or peer-mutated
/// publication can ever leave an earlier runtime's `write_id` intact!
fn write_trust_publication_meta_unlocked(
    list: &Path,
    mutated_key: &str,
    trusted: bool,
) -> Result<String, AtomicWriteError> {
    let (prev_rev, mut revoked_keys) = match read_trust_publication_meta_checked(list) {
        Ok(Some(m)) => (m.revision, m.revoked_keys),
        Ok(None) => (0, std::collections::BTreeSet::new()),
        Err(err) => return Err(AtomicWriteError::BeforePublish(err)),
    };
    if trusted {
        revoked_keys.remove(mutated_key);
    } else {
        revoked_keys.insert(mutated_key.to_owned());
    }
    let write_id = uuid::Uuid::now_v7().to_string();
    let meta = TrustPublicationMeta {
        revision: prev_rev.saturating_add(1),
        write_id: write_id.clone(),
        revoked_keys,
    };
    let encoded = serde_json::to_vec_pretty(&meta)
        .map_err(|e| AtomicWriteError::BeforePublish(io::Error::other(e)))?;
    let meta_path = trust_meta_path(list);
    let parent = meta_path.parent().ok_or_else(|| {
        AtomicWriteError::BeforePublish(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", meta_path.display()),
        ))
    })?;
    let seq = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".trust-meta-{}-{seq}.tmp", process::id()));
    let publish_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&encoded)?;
        f.sync_all()?;
        drop(f);
        #[cfg(windows)]
        windows_move_file_write_through(&tmp, &meta_path)?;
        #[cfg(not(windows))]
        fs::rename(&tmp, &meta_path)?;
        Ok(())
    })();
    if let Err(err) = publish_res {
        let _ = fs::remove_file(&tmp);
        return Err(AtomicWriteError::BeforePublish(err));
    }
    if let Err(dir_err) = sync_parent_dir_direct_os(parent) {
        return Err(AtomicWriteError::BeforePublish(dir_err));
    }
    Ok(write_id)
}

/// R39-P0-14: Unified outcome of trust publication shared across CLI and interactive callers so
/// a reported failure NEVER leaves an unacknowledged trust grant active on disk and live runtime
/// NEVER diverges from published disk trust state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TrustPublishOutcome {
    Clean,
    RevocationDirSyncWarning(String),
    GrantPublishedRevertFailed { dir_err: String, revert_err: String },
}

/// R39-P0-14: Consolidated trust grant/revocation publication helper used by BOTH CLI
/// (`goshcoder trust`) and interactive (`SessionRuntime::set_project_trust`).
/// - Pre-publication failures return `Err` with disk untouched.
/// - Post-rename dir-sync failure on revocation returns `Ok(RevocationDirSyncWarning)` because
///   revocation is visibly published on disk.
/// - Post-rename dir-sync failure on a new grant attempts atomic revert to `prev_trusted`; if
///   revert succeeds (or publishes revocation visibly), returns `Err` with disk back at `prev_trusted`.
///   Only when revert fails `BeforePublish` AND the grant remains visible on disk does it return
///   `Ok(GrantPublishedRevertFailed)` so callers synchronize honestly instead of reporting failure
///   while leaving an active grant on disk.
struct TrustedProjectsIoLockGuard {
    _in_proc: std::sync::MutexGuard<'static, ()>,
    lock_file: fs::File,
}

impl Drop for TrustedProjectsIoLockGuard {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

fn trusted_projects_in_proc_mutex(lock_path: &Path) -> &'static Mutex<()> {
    static LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, &'static Mutex<()>>>> = OnceLock::new();
    let key = lock_path
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .map(|p| {
            p.join(
                lock_path
                    .file_name()
                    .unwrap_or_else(|| OsStr::new("trusted-projects.json.lock")),
            )
        })
        .unwrap_or_else(|| lock_path.to_path_buf());
    let mut map = LOCKS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.entry(key)
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

/// R40-P0-15: Serializes ALL reads, writes, and compensating reverts of `trusted-projects.json`
/// across both in-process threads and separate OS processes (CLI vs interactive runtime) so
/// concurrent trust updates can never lose a revocation or grant.
fn lock_trusted_projects_io(list: &Path) -> Result<TrustedProjectsIoLockGuard, io::Error> {
    if let Some(parent) = list.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let lock_path = list.with_extension("json.lock");
    let in_proc_guard = trusted_projects_in_proc_mutex(&lock_path)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let lock_file = opts.open(&lock_path)?;
    lock_file.lock()?;
    Ok(TrustedProjectsIoLockGuard {
        _in_proc: in_proc_guard,
        lock_file,
    })
}

#[cfg(test)]
type TrustReadHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static AFTER_TRUST_READ_HOOK: OnceLock<Mutex<Option<TrustReadHook>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn arm_after_trust_read_hook_for_test(hook: Option<TrustReadHook>) {
    let mut slot = AFTER_TRUST_READ_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = hook;
}

pub(crate) fn apply_project_trust_in_checked(
    list: &Path,
    project_root: &Path,
    trusted: bool,
    prev_trusted: bool,
) -> Result<TrustPublishReport, String> {
    let key = trust_key(project_root);
    apply_trust_key_in_checked(list, &key, trusted, prev_trusted)
}

/// R49A2-F12: Publishes trust grant/revocation for an exact immutable trust key without
/// re-canonicalizing a potentially replaced path on disk.
pub(crate) fn apply_trust_key_in_checked(
    list: &Path,
    key: &str,
    trusted: bool,
    prev_trusted: bool,
) -> Result<TrustPublishReport, String> {
    let _trust_lock =
        lock_trusted_projects_io(list).map_err(|err| format!("lock project trust list: {err}"))?;
    // R43A-2-07 + R44A-2-07: Fail closed on unreadable/malformed trust store instead of treating
    // read errors as an empty list, and restore the exact locked on-disk predecessor (`locked_prev`)
    // on grant dir-sync revert so a stale untrusted runtime never erases a peer's pre-existing grant!
    let _ = prev_trusted;
    let locked_prev = read_trust_key_checked(list, key)
        .map_err(|err| format!("read project trust list: {err}"))?;
    let effective_prev = locked_prev;
    let disk_mutated = locked_prev != trusted;
    match set_trust_key_in_checked_unlocked(list, key, trusted) {
        Ok(write_id) => Ok(TrustPublishReport {
            outcome: TrustPublishOutcome::Clean,
            prev_disk_trusted: locked_prev,
            disk_mutated,
            publish_write_id: Some(write_id),
        }),
        Err((None, AtomicWriteError::BeforePublish(err))) => {
            Err(format!("record project trust: {err}"))
        }
        Err((Some(write_id), AtomicWriteError::BeforePublish(err))) => {
            if !trusted {
                return Ok(TrustPublishReport {
                    outcome: TrustPublishOutcome::RevocationDirSyncWarning(format!(
                        "Project trust revocation published on disk, but metadata persistence failed ({err})."
                    )),
                    prev_disk_trusted: locked_prev,
                    disk_mutated,
                    publish_write_id: Some(write_id),
                });
            }
            Err(format!("record project trust metadata: {err}"))
        }
        Err((write_id_opt, AtomicWriteError::AfterPublishDirSync(dir_err))) => {
            if !trusted {
                return Ok(TrustPublishReport {
                    outcome: TrustPublishOutcome::RevocationDirSyncWarning(format!(
                        "Project trust revocation published on disk, but parent directory durability sync failed ({dir_err})."
                    )),
                    prev_disk_trusted: locked_prev,
                    disk_mutated,
                    publish_write_id: write_id_opt,
                });
            }
            match set_trust_key_in_checked_unlocked(list, key, effective_prev) {
                Ok(_) => Err(format!(
                    "record project trust (parent directory durability sync failed: {dir_err}; reverted trust grant on disk cleanly)"
                )),
                Err((_, AtomicWriteError::AfterPublishDirSync(rev_dir_err))) => Err(format!(
                    "record project trust (parent directory durability sync failed: {dir_err}; reverted trust grant on disk with parent directory sync warning: {rev_dir_err})"
                )),
                Err((_, AtomicWriteError::BeforePublish(rev_err))) => {
                    if matches!(read_trust_key_checked(list, key), Ok(false)) {
                        Err(format!(
                            "record project trust (parent directory durability sync failed: {dir_err}; trust grant is not present on disk; revert check returned: {rev_err})"
                        ))
                    } else {
                        Ok(TrustPublishReport {
                            outcome: TrustPublishOutcome::GrantPublishedRevertFailed {
                                dir_err: dir_err.to_string(),
                                revert_err: rev_err.to_string(),
                            },
                            prev_disk_trusted: locked_prev,
                            disk_mutated,
                            publish_write_id: write_id_opt,
                        })
                    }
                }
            }
        }
    }
}

/// R41A-P0-09 + R42A-2-02 + R43A-2-01 + R43A-2-07: Atomic compare-and-swap trust compensation under
/// `lock_trusted_projects_io`. Reverts `project_root` back to `restore_to` ONLY when:
/// 1. Authoritative checked read of `trusted-projects.json` succeeds AND equals `expected_written`,
/// 2. `expected_write_id` is explicitly known (`Some(exp_wid)` — uncertain identity refuses
///    compensation!), AND
/// 3. Authoritative checked read of `trusted-projects.meta.json` matches `exp_wid` exactly
///    (guaranteed impossible after any peer mutation because every publisher advances metadata
///    BEFORE replacing `trusted-projects.json`!).
///
/// If another process independently modified or revoked trust in the meantime, preserves that
/// authoritative on-disk state untouched and returns it.
#[cfg(test)]
pub(crate) fn compensate_project_trust_in_if_unchanged(
    list: &Path,
    project_root: &Path,
    expected_written: bool,
    restore_to: bool,
    expected_write_id: Option<&str>,
) -> io::Result<bool> {
    let key = trust_key(project_root);
    compensate_trust_key_in_if_unchanged(
        list,
        &key,
        expected_written,
        restore_to,
        expected_write_id,
    )
}

/// R49A2-F12: Atomic compare-and-swap trust compensation keyed by an immutable startup-frozen key.
pub(crate) fn compensate_trust_key_in_if_unchanged(
    list: &Path,
    key: &str,
    expected_written: bool,
    restore_to: bool,
    expected_write_id: Option<&str>,
) -> io::Result<bool> {
    let _trust_lock = lock_trusted_projects_io(list)?;
    let current = read_trust_key_checked(list, key)?;
    if current != expected_written || current == restore_to {
        return Ok(current);
    }
    let Some(exp_wid) = expected_write_id.filter(|s| !s.trim().is_empty()) else {
        return Ok(current);
    };
    let live_wid = read_trust_publication_meta_checked(list)?.map(|m| m.write_id);
    if live_wid.as_deref() != Some(exp_wid) {
        return Ok(current);
    }
    match set_trust_key_in_checked_unlocked(list, key, restore_to) {
        Ok(_) | Err((_, AtomicWriteError::AfterPublishDirSync(_))) => {
            read_trust_key_checked(list, key)
        }
        Err((_, AtomicWriteError::BeforePublish(err))) => Err(err),
    }
}

fn set_trust_key_in_checked_unlocked(
    list: &Path,
    key: &str,
    trusted: bool,
) -> Result<String, (Option<String>, AtomicWriteError)> {
    // R43A-2-07: Checked read prevents overwriting unrelated project grants on transient I/O or
    // malformed-JSON errors.
    let mut entries = read_trusted_projects_checked(list)
        .map_err(|err| (None, AtomicWriteError::BeforePublish(err)))?;
    #[cfg(test)]
    {
        let hook = AFTER_TRUST_READ_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }
    entries.retain(|entry| entry != key);
    if trusted {
        entries.push(key.to_owned());
    }
    entries.sort();
    let encoded = serde_json::to_vec_pretty(&entries)
        .map_err(|e| (None, AtomicWriteError::BeforePublish(io::Error::other(e))))?;
    // R43A-2-01: Advance `trusted-projects.meta.json` STRICTLY BEFORE replacing
    // `trusted-projects.json`! If metadata write fails, abort BEFORE mutating `trusted-projects.json`
    // so NO publication can ever succeed while leaving a prior runtime's `write_id` intact!
    let write_id = match write_trust_publication_meta_unlocked(list, key, trusted) {
        Ok(wid) => wid,
        Err(err) => return Err((None, err)),
    };
    match atomic_write_checked(list, &encoded, 0o600) {
        Ok(()) => Ok(write_id),
        Err(AtomicWriteError::BeforePublish(err)) => {
            Err((None, AtomicWriteError::BeforePublish(err)))
        }
        Err(AtomicWriteError::AfterPublishDirSync(first_err)) => {
            if sync_parent_dir_for_path(list).is_ok() {
                Ok(write_id)
            } else {
                Err((
                    Some(write_id),
                    AtomicWriteError::AfterPublishDirSync(first_err),
                ))
            }
        }
    }
}

pub fn btw_path() -> PathBuf {
    agent_dir().join("pi-btw.json")
}

pub fn aperture_path() -> PathBuf {
    aperture_path_in(&agent_dir())
}

/// pi's `extensions/aperture.json` inside an explicit agent directory.
pub fn aperture_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("extensions").join("aperture.json")
}

pub fn aperture_cache_path() -> PathBuf {
    aperture_cache_path_in(&agent_dir())
}

/// The synchronized Aperture snapshot inside an explicit agent directory.
pub fn aperture_cache_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("extensions").join("aperture-cache.json")
}

/// Which session of a driven coding agent belongs to which GoshCoder
/// session, so that continuing one continues the other. Ids only.
pub fn agent_sessions_path() -> PathBuf {
    agent_dir().join("extensions").join("agent-sessions.json")
}

/// The models each driven coding agent last said it offers, which the
/// catalog adds to that provider's bundled ones.
/// What the user saved about the coding agents GoshCoder runs: whether
/// they are given full permissions in every session.
pub fn agent_settings_path() -> PathBuf {
    agent_dir().join("extensions").join("agent-settings.json")
}

pub fn agent_models_path() -> PathBuf {
    agent_models_path_in(&agent_dir())
}

/// [`agent_models_path`] inside an explicit agent directory.
pub fn agent_models_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("extensions").join("agent-models.json")
}

pub fn sessions_dir() -> PathBuf {
    agent_dir().join("sessions")
}

pub fn prompts_dir() -> PathBuf {
    agent_dir().join("prompts")
}

pub fn default_model_path() -> PathBuf {
    agent_dir().join("default-model")
}

/// Returns the per-user planner state file shared by every window open on
/// `workspace_root`. See [`planner_state_path_in`] for the key format.
pub fn planner_state_path(workspace_root: &Path) -> PathBuf {
    planner_state_path_in(&agent_dir(), workspace_root)
}

/// Returns `<agent_dir>/planner/<key>.json` for a workspace.
///
/// `workspace_root` must already be canonical: the key hashes the path text
/// as given, so two spellings of one directory would otherwise map to two
/// files. The key is the first 16 bytes of the SHA-256 of that text in
/// lower-case hex, followed by a sanitized basename so a directory listing
/// stays readable. Only the hash distinguishes workspaces.
pub fn planner_state_path_in(agent_dir: &Path, workspace_root: &Path) -> PathBuf {
    let digest = Sha256::digest(workspace_root.to_string_lossy().as_bytes());
    let mut key = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let label = planner_label(workspace_root);
    if !label.is_empty() {
        key.push('-');
        key.push_str(&label);
    }
    key.push_str(".json");
    agent_dir.join(PLANNER_DIR_NAME).join(key)
}

/// Reduces a workspace basename to at most 40 ASCII letters, digits, `-`,
/// and `_`. Runs of other characters collapse to one underscore.
fn planner_label(workspace_root: &Path) -> String {
    let basename = workspace_root
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let mut label = String::new();
    for character in basename.chars() {
        let character = if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            character
        } else {
            '_'
        };
        if character == '_' && label.ends_with('_') {
            continue;
        }
        if label.len() == MAX_PLANNER_LABEL_CHARS {
            break;
        }
        label.push(character);
    }
    label.trim_matches('_').to_owned()
}

/// Reads the remembered model, treating unavailable, malformed, or oversized
/// data as absent. The bounded read keeps a corrupted config file from being
/// loaded into every interactive startup.
pub fn read_default_model() -> String {
    read_default_model_from(&default_model_path())
}

/// Writes the remembered model via a same-directory temporary file and atomic
/// rename. The file is user-readable only on Unix, where permission bits carry
/// that guarantee.
pub fn write_default_model(model: &str) -> io::Result<()> {
    let path = default_model_path();
    atomic_write(&path, format!("{}\n", model.trim()).as_bytes(), 0o600)
}

/// Creates the agent configuration directory with user-only permissions where
/// the platform supports Unix permission bits.
pub fn ensure_agent_dir() -> io::Result<PathBuf> {
    let dir = agent_dir();
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn user_home() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_tilde_with_home(path: &Path, home: Option<&Path>) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if text == "~" {
        return home.map_or_else(|| path.to_path_buf(), Path::to_path_buf);
    }
    let remainder = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"));
    match (remainder, home) {
        (Some(remainder), Some(home)) => home.join(remainder),
        _ => path.to_path_buf(),
    }
}

/// Whether [`agent_dir_from`] has something better than the working
/// directory to put the agent directory under.
fn agent_dir_is_anchored(override_dir: Option<&OsStr>, home: Option<&Path>) -> bool {
    override_dir.is_some_and(|path| !path.is_empty()) || home.is_some()
}

pub(crate) fn agent_dir_from(override_dir: Option<&OsStr>, home: Option<&Path>) -> PathBuf {
    if let Some(override_dir) = override_dir.filter(|path| !path.is_empty()) {
        return expand_tilde_with_home(Path::new(override_dir), home);
    }
    home.map_or_else(
        || PathBuf::from(DIR_NAME).join("agent"),
        |home| home.join(DIR_NAME).join("agent"),
    )
}

fn read_default_model_from(path: &Path) -> String {
    let Ok(contents) = fs::read(path) else {
        return String::new();
    };
    if contents.len() > MAX_DEFAULT_MODEL_BYTES {
        return String::new();
    }
    String::from_utf8(contents)
        .map(|contents| contents.trim().to_owned())
        .unwrap_or_default()
}

/// Returns true for transient Windows NTFS sharing/delete-pending errors
/// observed when a file is atomically replaced while another reader or writer
/// briefly holds a handle to it.
#[cfg(windows)]
pub(crate) fn is_transient_windows_fs_contention(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// R37-P0-10: Separates pre-publication failures (previous destination untouched; rollback safe)
/// from post-rename parent-directory sync failures (new file IS visibly published at `path`,
/// durability uncertain; transactional callers MUST NOT roll back disk/session/Ralph against an
/// already published commit!).
#[derive(Debug)]
pub(crate) enum AtomicWriteError {
    BeforePublish(io::Error),
    AfterPublishDirSync(io::Error),
}

impl AtomicWriteError {
    pub(crate) fn into_io(self) -> io::Error {
        match self {
            Self::BeforePublish(err) | Self::AfterPublishDirSync(err) => err,
        }
    }
}

pub(crate) fn atomic_write(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    atomic_write_checked(path, contents, mode).map_err(AtomicWriteError::into_io)
}

pub(crate) fn atomic_write_checked(
    path: &Path,
    contents: &[u8],
    mode: u32,
) -> Result<(), AtomicWriteError> {
    #[cfg(not(unix))]
    let _ = mode;
    let parent = path.parent().ok_or_else(|| {
        AtomicWriteError::BeforePublish(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        ))
    })?;
    fs::create_dir_all(parent).map_err(AtomicWriteError::BeforePublish)?;

    let file_name = path.file_name().ok_or_else(|| {
        AtomicWriteError::BeforePublish(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        ))
    })?;
    let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        process::id(),
        sequence
    ));

    let publish_result: io::Result<()> = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(mode);
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        // R36-P1-10 + R37-P2-02: Establish exact permissions on the temporary file STRICTLY BEFORE
        // syncing and atomic rename so a chmod failure leaves any previous destination completely
        // untouched and never publishes a temporary permission state!
        #[cfg(unix)]
        set_temp_file_permissions_for_atomic_write(&file, mode)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        windows_move_file_write_through(&temporary, path)?;
        #[cfg(not(windows))]
        fs::rename(&temporary, path)?;
        Ok(())
    })();

    if let Err(err) = publish_result {
        let _ = fs::remove_file(&temporary);
        return Err(AtomicWriteError::BeforePublish(err));
    }

    // R36-P1-10 + R37-P0-10 + R42A-09: Synchronize destination parent directory on BOTH Unix and
    // Windows AFTER rename so the replaced directory entry is crash-durable before callers advance
    // or prune accounting journals — reporting any dir-sync failure distinctly as
    // `AfterPublishDirSync`!
    if let Err(err) = sync_parent_dir_for_atomic_write(parent, Some(path)) {
        return Err(AtomicWriteError::AfterPublishDirSync(err));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn windows_move_file_write_through(src: &Path, dst: &Path) -> io::Result<()> {
    let mut last_err = None;
    for attempt in 0..20u32 {
        match windows_move_file_write_through_once(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_windows_fs_contention(&err) => {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(
                    u64::from(attempt + 1).min(10) * 2,
                ));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("MoveFileExW retry exhausted")))
}

#[cfg(windows)]
fn windows_move_file_write_through_once(src: &Path, dst: &Path) -> io::Result<()> {
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Both pointers are valid NUL-terminated UTF-16 buffers alive for the duration of the
    // synchronous Win32 `MoveFileExW` call.
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// R37-P0-10 + R42A-09: Retries parent-directory durability synchronization for `path` on BOTH
/// Unix (`fsync` on parent dir) and Windows (`FlushFileBuffers` on `FILE_FLAG_BACKUP_SEMANTICS`
/// writable parent directory handle).
pub(crate) fn sync_parent_dir_for_path(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    sync_parent_dir_for_atomic_write(parent, Some(path))
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_FILTER: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(unix)]
    static FAIL_NEXT_ATOMIC_WRITE_CHMOD_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    #[cfg(unix)]
    static FAIL_NEXT_ATOMIC_WRITE_CHMOD_SKIP: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
}

/// R36-P1-10 + R36-P2-03 + R42A-09 test helper (thread-local so parallel tests never interfere):
/// injects a single parent-directory sync failure during the next `atomic_write` (Unix & Windows).
#[cfg(test)]
pub fn arm_atomic_write_dir_sync_failure_once_for_test() {
    arm_atomic_write_dir_sync_failures_for_test(1);
}

/// R37-P0-10 + R42A-09 test helper: injects `count` consecutive parent-directory sync failures on
/// the current thread (Unix & Windows).
#[cfg(test)]
pub fn arm_atomic_write_dir_sync_failures_for_test(count: u32) {
    FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_FILTER.with(|f| *f.borrow_mut() = None);
    FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_COUNT.with(|c| c.set(count));
}

/// R38-P0-02 + R38-P0-09 + R42A-09 test helper: injects `count` consecutive parent-directory sync
/// failures strictly for atomic writes whose file name contains `name_substring` (Unix & Windows).
#[cfg(test)]
pub fn arm_atomic_write_dir_sync_failures_for_file_for_test(name_substring: &str, count: u32) {
    FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_FILTER
        .with(|f| *f.borrow_mut() = Some(name_substring.to_owned()));
    FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_COUNT.with(|c| c.set(count));
}

/// R37-P2-02 test helper: injects a single pre-publication `set_permissions` failure on the
/// temporary file during the next `atomic_write` to verify the previous destination is never
/// overwritten or published with a temporary permission mode.
#[cfg(all(unix, test))]
pub fn arm_atomic_write_chmod_failure_once_for_test() {
    arm_atomic_write_chmod_failures_after_skip_for_test(0, 1);
}

/// R39-P0-14 test helper: injects a pre-publication `set_permissions` failure after skipping `skip`
/// `atomic_write` calls on the current thread (e.g. `skip = 1` lets a trust grant publish and then
/// fails its subsequent atomic revert before publication).
#[cfg(all(unix, test))]
pub fn arm_atomic_write_chmod_failure_after_skip_for_test(skip: u32) {
    arm_atomic_write_chmod_failures_after_skip_for_test(skip, 1);
}

/// R40-P0-16 test helper: injects `count` consecutive pre-publication `set_permissions` failures
/// after skipping `skip` `atomic_write` calls on the current thread (`count = 0` disarms).
#[cfg(all(unix, test))]
pub fn arm_atomic_write_chmod_failures_after_skip_for_test(skip: u32, count: u32) {
    FAIL_NEXT_ATOMIC_WRITE_CHMOD_SKIP.with(|s| s.set(skip));
    FAIL_NEXT_ATOMIC_WRITE_CHMOD_COUNT.with(|c| c.set(count));
}

#[cfg(unix)]
fn set_temp_file_permissions_for_atomic_write(file: &fs::File, mode: u32) -> io::Result<()> {
    #[cfg(test)]
    {
        let should_fail = FAIL_NEXT_ATOMIC_WRITE_CHMOD_COUNT.with(|c| {
            let rem = c.get();
            if rem == 0 {
                return false;
            }
            let skip = FAIL_NEXT_ATOMIC_WRITE_CHMOD_SKIP.with(|s| s.get());
            if skip > 0 {
                FAIL_NEXT_ATOMIC_WRITE_CHMOD_SKIP.with(|s| s.set(skip - 1));
                false
            } else {
                c.set(rem - 1);
                true
            }
        });
        if should_fail {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected atomic_write pre-rename set_permissions failure",
            ));
        }
    }
    file.set_permissions(fs::Permissions::from_mode(mode))
}

fn sync_parent_dir_for_atomic_write(parent: &Path, target: Option<&Path>) -> io::Result<()> {
    #[cfg(test)]
    {
        let filter_matches = FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_FILTER.with(|f| {
            let guard = f.borrow();
            match guard.as_deref() {
                None => true,
                Some(substr) => target
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(substr)),
            }
        });
        if filter_matches
            && FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_COUNT.with(|c| {
                let cur = c.get();
                if cur > 0 {
                    c.set(cur - 1);
                    if cur == 1 {
                        FAIL_NEXT_ATOMIC_WRITE_DIR_SYNC_FILTER.with(|f| *f.borrow_mut() = None);
                    }
                    true
                } else {
                    false
                }
            })
        {
            return Err(io::Error::other(
                "injected atomic_write parent directory fsync failure",
            ));
        }
    }
    let _ = target;
    sync_parent_dir_direct_os(parent)
}

/// R42A-09: Direct OS parent-directory durability barrier on BOTH Unix (`fsync` on parent dir)
/// and Windows (`CreateFileW(..., FILE_FLAG_BACKUP_SEMANTICS)` + `FlushFileBuffers`), used by both
/// `sync_parent_dir_for_atomic_write` and write-ahead publish-intent fence durability.
pub(crate) fn sync_parent_dir_direct_os(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = fs::File::open(parent)?;
        dir.sync_all()
    }
    #[cfg(windows)]
    {
        // R42A-09: Perform genuine Win32 directory durability synchronization via
        // `CreateFileW(..., GENERIC_READ|GENERIC_WRITE, FILE_SHARE_*, OPEN_EXISTING,
        // FILE_FLAG_BACKUP_SEMANTICS)` + `FlushFileBuffers` (`File::sync_all()`).
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let dir = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)?;
        dir.sync_all()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = parent;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        env::temp_dir().join(format!("goshcoder-rust-{label}-{}-{nonce}", process::id()))
    }

    #[test]
    fn project_trust_is_recorded_per_resolved_directory() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-trust-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        let project = root.join("project");
        let other = root.join("other");
        fs::create_dir_all(&project).expect("project");
        fs::create_dir_all(&other).expect("other");
        let list = root.join("agent").join("trusted-projects.json");

        assert!(
            !is_project_trusted_in(&list, &project),
            "nothing is trusted by default"
        );
        set_project_trusted_in(&list, &project, true).expect("trust");
        assert!(is_project_trusted_in(&list, &project));
        assert!(
            is_project_trusted_in(&list, &project.join(".")),
            "same directory, other spelling"
        );
        assert!(!is_project_trusted_in(&list, &other));
        set_project_trusted_in(&list, &project, true).expect("trust twice");
        assert_eq!(read_trusted_projects(&list).len(), 1, "no duplicates");
        set_project_trusted_in(&list, &project, false).expect("revoke");
        assert!(!is_project_trusted_in(&list, &project));

        fs::write(&list, b"not json").expect("corrupt");
        assert!(
            !is_project_trusted_in(&list, &project),
            "unreadable means untrusted"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_home_is_refused_rather_than_relative() {
        assert!(!agent_dir_is_anchored(None, None));
        assert!(!agent_dir_is_anchored(Some(OsStr::new("")), None));
        assert!(agent_dir_is_anchored(None, Some(Path::new("/home/user"))));
        assert!(agent_dir_is_anchored(Some(OsStr::new("/srv/agent")), None));
    }

    #[test]
    fn expands_only_supported_tilde_forms() {
        let home = Path::new("/home/example");

        assert_eq!(expand_tilde_with_home(Path::new("~"), Some(home)), home);
        assert_eq!(
            expand_tilde_with_home(Path::new("~/agent"), Some(home)),
            home.join("agent")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~\\agent"), Some(home)),
            home.join("agent")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~another/agent"), Some(home)),
            PathBuf::from("~another/agent")
        );
    }

    #[test]
    fn agent_directory_keeps_existing_layout() {
        let home = Path::new("/home/example");
        assert_eq!(
            agent_dir_from(None, Some(home)),
            PathBuf::from("/home/example/.goshcoder/agent")
        );
        assert_eq!(
            agent_dir_from(Some(OsStr::new("~/custom")), Some(home)),
            PathBuf::from("/home/example/custom")
        );
    }

    #[test]
    fn planner_state_path_is_stable_and_sanitized() {
        let agent = Path::new("/home/example/.goshcoder/agent");
        let root = Path::new("/srv/repos/My Project!");
        let path = planner_state_path_in(agent, root);
        assert_eq!(
            path,
            agent
                .join("planner")
                .join("c4f1efc5c4ff38c46cc7820baba3c2da-My_Project.json")
        );
        assert_ne!(
            path,
            planner_state_path_in(agent, Path::new("/srv/repos/My Project"))
        );

        let long = planner_state_path_in(agent, &Path::new("/srv").join("a".repeat(100)));
        let name = long.file_name().and_then(OsStr::to_str).expect("name");
        assert_eq!(name.len(), 32 + 1 + MAX_PLANNER_LABEL_CHARS + ".json".len());

        let bare = planner_state_path_in(agent, Path::new("/"));
        let name = bare.file_name().and_then(OsStr::to_str).expect("name");
        assert_eq!(name.len(), 32 + ".json".len());
        assert!(!name.contains('-'));
    }

    #[test]
    fn model_file_is_bounded_and_atomically_replaced() {
        let dir = test_dir("default-model");
        let path = dir.join("default-model");
        atomic_write(&path, b"vendor/model\n", 0o600).expect("write first model");
        assert_eq!(read_default_model_from(&path), "vendor/model");

        atomic_write(&path, b"vendor/replaced\n", 0o600).expect("replace model");
        assert_eq!(read_default_model_from(&path), "vendor/replaced");

        File::create(&path)
            .and_then(|mut file| file.write_all(&vec![b'x'; MAX_DEFAULT_MODEL_BYTES + 1]))
            .expect("write oversized model");
        assert!(read_default_model_from(&path).is_empty());
        fs::remove_dir_all(dir).expect("remove test directory");
    }
}
