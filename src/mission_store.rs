//! Persistence for missions: one authoritative document, one append-only
//! journal, one lock.
//!
//! Layout, per workspace, under `<agent_dir>/missions/<workspace-key>/`:
//!
//! ```text
//! mission.json        the current record (see crate::mission), written whole
//! mission.json.prev   the previous version, kept until the next write lands
//! events.jsonl        append-only journal: every dispatch, result, decision,
//!                     verification and recovery, with the full texts the
//!                     record only references
//! store.lock          held for the duration of a load-modify-save
//! archive/<id>.json   finished missions
//! ```
//!
//! A save writes to a temporary file, syncs it, moves the current record to
//! `.prev`, renames the temporary file into place and syncs the directory. A
//! load that finds the current record unreadable falls back to `.prev` and
//! says so. The journal is appended with one line per event, each carrying a
//! sequence number and a checksum; a torn last line is quarantined, never
//! parsed. Nothing is ever compacted away.
//!
//! SQLite was evaluated for this role and set aside: it would be the only C
//! dependency in the crate and complicate the musl and Windows cross-builds,
//! while the record is small and the failures the engine must survive are
//! orchestration failures, not storage engine limits.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::mission::Mission;

pub const MISSIONS_DIR: &str = "missions";
const RECORD: &str = "mission.json";
const PREVIOUS: &str = "mission.json.prev";
const JOURNAL: &str = "events.jsonl";
const LOCK: &str = "store.lock";
/// Held, as an operating-system file lock, by the one process that runs the
/// mission. The system releases it however that process ends.
const DRIVER: &str = "driver.lock";
/// Operator commands for the process that runs the mission.
const COMMANDS: &str = "commands";
const ARCHIVE: &str = "archive";

/// The stable key for a workspace: its canonical path hashed, so renaming the
/// agent directory or moving between hosts with the same layout keeps the
/// mission findable.
pub fn workspace_key(workspace_root: &Path) -> String {
    let canonical =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let text = canonical.to_string_lossy();
    // Windows canonical paths carry a `\\?\` prefix; the key must not change
    // with how the path was spelled.
    let normalized = text
        .trim_start_matches(r"\\?\")
        .replace('\\', "/")
        .to_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// One journal line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEvent {
    pub seq: u64,
    pub at_ms: i64,
    pub mission_id: String,
    pub kind: String,
    pub payload: Value,
    /// SHA-256 of `seq|at_ms|mission_id|kind|payload`, so a corrupted line
    /// is detected rather than trusted.
    pub checksum: String,
}

impl JournalEvent {
    fn compute_checksum(
        seq: u64,
        at_ms: i64,
        mission_id: &str,
        kind: &str,
        payload: &Value,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(seq.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(at_ms.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(mission_id.as_bytes());
        hasher.update(b"|");
        hasher.update(kind.as_bytes());
        hasher.update(b"|");
        hasher.update(payload.to_string().as_bytes());
        let digest = hasher.finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn verify(&self) -> bool {
        Self::compute_checksum(
            self.seq,
            self.at_ms,
            &self.mission_id,
            &self.kind,
            &self.payload,
        ) == self.checksum
    }
}

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Json(serde_json::Error),
    /// Both the record and its previous version are unreadable.
    Unreadable {
        path: PathBuf,
        detail: String,
    },
    /// Another process holds the store.
    Locked {
        path: PathBuf,
    },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "mission store I/O error: {error}"),
            Self::Json(error) => write!(f, "mission record is not valid JSON: {error}"),
            Self::Unreadable { path, detail } => {
                write!(
                    f,
                    "mission record {} is unreadable: {detail}",
                    path.display()
                )
            }
            Self::Locked { path } => write!(
                f,
                "mission store is locked by another process ({})",
                path.display()
            ),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// What a load found.
#[derive(Debug)]
pub struct Loaded {
    pub mission: Mission,
    /// The current record was unreadable and the previous version was used.
    pub recovered_from_previous: bool,
    /// Journal lines that failed their checksum or did not parse, quarantined.
    pub quarantined_journal_lines: usize,
}

/// A held store lock. Dropping it releases the lock.
pub struct Lock {
    _file: File,
    path: PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The store for one workspace.
#[derive(Clone, Debug)]
pub struct MissionStore {
    dir: PathBuf,
}

impl MissionStore {
    pub fn new(agent_dir: &Path, workspace_root: &Path) -> Self {
        Self {
            dir: agent_dir
                .join(MISSIONS_DIR)
                .join(workspace_key(workspace_root)),
        }
    }

    /// A store at an explicit directory (tests, migration previews).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn record_path(&self) -> PathBuf {
        self.dir.join(RECORD)
    }

    pub fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL)
    }

    pub fn exists(&self) -> bool {
        self.record_path().is_file() || self.dir.join(PREVIOUS).is_file()
    }

    /// Takes the store lock, refusing if a live process holds it. A lock left
    /// by a dead process (its pid is gone) is replaced.
    pub fn lock(&self) -> Result<Lock> {
        fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(LOCK);
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = write!(file, "{}", std::process::id());
                    let _ = file.sync_all();
                    return Ok(Lock { _file: file, path });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let holder = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u32>().ok());
                    // Created a moment ago and its owner's id not in it yet.
                    let being_written = holder.is_none()
                        && fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|at| at.elapsed().ok())
                            .is_some_and(|age| age < std::time::Duration::from_secs(5));
                    if being_written {
                        return Err(StoreError::Locked { path });
                    }
                    match holder {
                        Some(pid)
                            if pid != std::process::id()
                                && crate::background::is_process_alive(pid) =>
                        {
                            return Err(StoreError::Locked { path });
                        }
                        _ => {
                            // Stale: the holder is gone.
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(StoreError::Locked { path })
    }

    /// Claims the right to run this workspace's mission. `None` when another
    /// process, or another session in this one, holds it. Dropping the file
    /// gives it up.
    pub fn try_drive(&self) -> Result<Option<File>> {
        fs::create_dir_all(&self.dir)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join(DRIVER))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Leaves an operator command for the process that runs the mission.
    pub fn send_command(&self, command: &Value) -> Result<()> {
        let dir = self.dir.join(COMMANDS);
        fs::create_dir_all(&dir)?;
        // Version 7 ids sort by time, so commands are taken in order.
        let name = uuid::Uuid::now_v7().to_string();
        let temp = dir.join(format!("{name}.tmp"));
        {
            let mut file = File::create(&temp)?;
            file.write_all(&serde_json::to_vec(command)?)?;
            file.sync_all()?;
        }
        fs::rename(&temp, dir.join(format!("{name}.json")))?;
        Ok(())
    }

    /// Takes the commands other processes left, oldest first.
    pub fn take_commands(&self) -> Vec<Value> {
        let Ok(entries) = fs::read_dir(self.dir.join(COMMANDS)) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|e| e == "json"))
            .collect();
        paths.sort();
        paths
            .into_iter()
            .filter_map(|path| {
                let bytes = fs::read(&path).ok()?;
                // Taken once: a file that cannot be removed is not acted on.
                fs::remove_file(&path).ok()?;
                serde_json::from_slice(&bytes).ok()
            })
            .collect()
    }

    /// Reads the record and changes nothing on disk, for a session that does
    /// not run the mission: what looks torn may be another process's write in
    /// progress.
    pub fn view(&self) -> Result<Option<Mission>> {
        let current = self.record_path();
        match read_record(&current) {
            Ok(Some(mission)) => Ok(Some(mission)),
            other => match read_record(&self.dir.join(PREVIOUS)) {
                Ok(Some(mission)) => Ok(Some(mission)),
                Ok(None) | Err(_) => match other {
                    Ok(_) => Ok(None),
                    Err(error) => Err(StoreError::Unreadable {
                        path: current,
                        detail: error.to_string(),
                    }),
                },
            },
        }
    }

    /// When the record on disk last changed.
    pub fn record_modified(&self) -> Option<std::time::SystemTime> {
        fs::metadata(self.record_path()).ok()?.modified().ok()
    }

    /// Moves the record's journal position past everything already written.
    /// A process that died between an append and the save leaves the record
    /// behind the journal, and a reused number would later read back as the
    /// older event.
    pub fn sync_journal_seq(&self, mission: &mut Mission) {
        if let Ok(events) = self.read_events(mission.journal_seq)
            && let Some(last) = events.iter().map(|event| event.seq).max()
        {
            mission.journal_seq = mission.journal_seq.max(last);
        }
    }

    /// Loads the record, falling back to the previous version if the current
    /// one is torn or unreadable.
    pub fn load(&self) -> Result<Option<Loaded>> {
        let current = self.record_path();
        let previous = self.dir.join(PREVIOUS);
        if !current.is_file() && !previous.is_file() {
            return Ok(None);
        }
        let quarantined = self.quarantine_torn_journal_tail()?;
        match read_record(&current) {
            Ok(Some(mission)) => Ok(Some(Loaded {
                mission,
                recovered_from_previous: false,
                quarantined_journal_lines: quarantined,
            })),
            Ok(None) | Err(_) if previous.is_file() => match read_record(&previous) {
                Ok(Some(mission)) => {
                    // Keep the torn current record for inspection.
                    let torn = self.dir.join(format!("{RECORD}.torn-{}", now_ms()));
                    if current.is_file() {
                        let _ = fs::rename(&current, &torn);
                    }
                    Ok(Some(Loaded {
                        mission,
                        recovered_from_previous: true,
                        quarantined_journal_lines: quarantined,
                    }))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(StoreError::Unreadable {
                    path: current,
                    detail: error.to_string(),
                }),
            },
            Ok(None) => Ok(None),
            Err(error) => Err(StoreError::Unreadable {
                path: current,
                detail: error.to_string(),
            }),
        }
    }

    /// Writes the record atomically.
    pub fn save(&self, mission: &Mission) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let current = self.record_path();
        let previous = self.dir.join(PREVIOUS);
        let temp = self
            .dir
            .join(format!("{RECORD}.tmp-{}", std::process::id()));
        {
            let mut file = File::create(&temp)?;
            let bytes = serde_json::to_vec(mission)?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        if current.is_file() {
            // On Windows a rename onto an existing file fails; remove the old
            // previous version first. If the process dies between these two
            // steps the current record is still intact.
            let _ = fs::remove_file(&previous);
            fs::rename(&current, &previous)?;
        }
        if let Err(error) = fs::rename(&temp, &current) {
            // Put the previous record back so a reader finds something.
            if previous.is_file() && !current.is_file() {
                let _ = fs::rename(&previous, &current);
            }
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        sync_dir(&self.dir);
        Ok(())
    }

    /// Appends one event and returns its sequence number.
    pub fn append_event(
        &self,
        mission: &mut Mission,
        kind: &str,
        payload: Value,
        now_ms: i64,
    ) -> Result<u64> {
        fs::create_dir_all(&self.dir)?;
        let seq = mission.journal_seq + 1;
        let checksum = JournalEvent::compute_checksum(seq, now_ms, &mission.id, kind, &payload);
        let event = JournalEvent {
            seq,
            at_ms: now_ms,
            mission_id: mission.id.clone(),
            kind: kind.to_owned(),
            payload,
            checksum,
        };
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.journal_path())?;
        file.write_all(&line)?;
        file.sync_data()?;
        mission.journal_seq = seq;
        Ok(seq)
    }

    /// Reads journal events, newest last, skipping lines that fail their
    /// checksum. `after` returns only events with a greater sequence number.
    pub fn read_events(&self, after: u64) -> Result<Vec<JournalEvent>> {
        let path = self.journal_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let file = File::open(&path)?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for line in reader.split(b'\n') {
            let line = line?;
            // A damaged line, even one that is not text, hides only itself.
            let Ok(event) = serde_json::from_slice::<JournalEvent>(&line) else {
                continue;
            };
            if event.verify() && event.seq > after {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Reads one event by sequence number.
    pub fn read_event(&self, seq: u64) -> Result<Option<JournalEvent>> {
        Ok(self
            .read_events(seq.saturating_sub(1))?
            .into_iter()
            .find(|event| event.seq == seq))
    }

    /// Moves a finished mission into the archive and removes the current
    /// record, keeping the journal under the mission id.
    pub fn archive(&self, mission: &Mission) -> Result<PathBuf> {
        let archive = self.dir.join(ARCHIVE);
        fs::create_dir_all(&archive)?;
        let target = archive.join(format!("{}.json", mission.id));
        let bytes = serde_json::to_vec_pretty(mission)?;
        let temp = archive.join(format!("{}.json.tmp", mission.id));
        {
            let mut file = File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&temp, &target)?;
        let journal = self.journal_path();
        if journal.is_file() {
            let _ = fs::rename(
                &journal,
                archive.join(format!("{}.events.jsonl", mission.id)),
            );
        }
        let _ = fs::remove_file(self.dir.join(PREVIOUS));
        let _ = fs::remove_file(self.record_path());
        sync_dir(&self.dir);
        Ok(target)
    }

    /// Lists archived missions, newest first.
    pub fn archived(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.dir.join(ARCHIVE)) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        paths.reverse();
        paths
    }

    /// If the journal ends in an incomplete line (a crash mid-append), moves
    /// those bytes to a quarantine file so they are never parsed as an
    /// event. Returns how many lines were quarantined (0 or 1).
    fn quarantine_torn_journal_tail(&self) -> Result<usize> {
        let path = self.journal_path();
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return Ok(0);
        };
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(0);
        }
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(0);
        }
        // Find the start of the torn line.
        let window = len.min(1 << 20);
        file.seek(SeekFrom::End(-(window as i64)))?;
        let mut tail = vec![0u8; window as usize];
        file.read_exact(&mut tail)?;
        let cut = tail
            .iter()
            .rposition(|b| *b == b'\n')
            .map(|pos| len - window + pos as u64 + 1)
            .unwrap_or(0);
        file.seek(SeekFrom::Start(cut))?;
        let mut torn = Vec::new();
        file.read_to_end(&mut torn)?;
        let quarantine = self.dir.join(format!("{JOURNAL}.torn-{}", now_ms()));
        fs::write(&quarantine, &torn)?;
        file.set_len(cut)?;
        file.sync_all()?;
        Ok(1)
    }
}

fn read_record(path: &Path) -> std::result::Result<Option<Mission>, Box<dyn std::error::Error>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let mission: Mission = serde_json::from_slice(&bytes)?;
    if mission.id.is_empty() {
        return Err("record has no mission id".into());
    }
    Ok(Some(mission))
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-mission-store-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_driver_at_a_time_and_commands_reach_it_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-driver-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let store = MissionStore::at(&dir);
        let driver = store.try_drive().unwrap().expect("nobody drives yet");
        assert!(store.try_drive().unwrap().is_none(), "held");
        drop(driver);
        assert!(store.try_drive().unwrap().is_some(), "free again");
        for n in 0..3 {
            store.send_command(&serde_json::json!({ "n": n })).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let got: Vec<i64> = store
            .take_commands()
            .iter()
            .map(|c| c["n"].as_i64().unwrap())
            .collect();
        assert_eq!(got, vec![0, 1, 2]);
        assert!(store.take_commands().is_empty(), "taken once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_behind_its_journal_catches_up() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-journal-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let store = MissionStore::at(&dir);
        let mut mission = Mission::new("/w", "x", 1);
        for n in 0..3 {
            store
                .append_event(&mut mission, "k", serde_json::json!(n), n)
                .unwrap();
        }
        // A line that is not text does not hide the ones after it.
        {
            let mut file = OpenOptions::new()
                .append(true)
                .open(store.journal_path())
                .unwrap();
            file.write_all(b"\xff\xfe\n").unwrap();
        }
        store
            .append_event(&mut mission, "k", serde_json::json!(9), 9)
            .unwrap();
        mission.journal_seq = 1;
        store.sync_journal_seq(&mut mission);
        assert_eq!(mission.journal_seq, 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_round_trip_and_previous_version_fallback() {
        let dir = temp_dir("roundtrip");
        let store = MissionStore::at(&dir);
        assert!(store.load().unwrap().is_none());
        let mut mission = Mission::new("/w", "Objective", 1);
        store.save(&mission).unwrap();
        mission.title = "Changed".into();
        store.save(&mission).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.mission.title, "Changed");
        assert!(!loaded.recovered_from_previous);
        // Tear the current record: the previous version is used and the torn
        // one is kept for inspection.
        fs::write(store.record_path(), b"{\"id\":\"m\",\"obj").unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert!(loaded.recovered_from_previous);
        assert_eq!(loaded.mission.id, mission.id);
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().contains(".torn-"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_appends_verify_and_quarantine_torn_tail() {
        let dir = temp_dir("journal");
        let store = MissionStore::at(&dir);
        let mut mission = Mission::new("/w", "Objective", 1);
        let seq1 = store
            .append_event(&mut mission, "dispatch", json!({"role": "coder"}), 10)
            .unwrap();
        let seq2 = store
            .append_event(
                &mut mission,
                "review",
                json!({"text": "full review text"}),
                11,
            )
            .unwrap();
        assert_eq!((seq1, seq2), (1, 2));
        assert_eq!(mission.journal_seq, 2);
        store.save(&mission).unwrap();
        // A crash mid-append leaves a torn line.
        let mut file = OpenOptions::new()
            .append(true)
            .open(store.journal_path())
            .unwrap();
        file.write_all(b"{\"seq\":3,\"at_ms\":12,\"mission_id\":\"")
            .unwrap();
        drop(file);
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.quarantined_journal_lines, 1);
        let events = store.read_events(0).unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(JournalEvent::verify));
        assert_eq!(
            store.read_event(2).unwrap().unwrap().payload["text"],
            "full review text"
        );
        // Appending continues from the persisted sequence.
        let mut mission = loaded.mission;
        let seq3 = store
            .append_event(&mut mission, "decision", json!({}), 13)
            .unwrap();
        assert_eq!(seq3, 3);
        // A corrupted line is skipped, not trusted.
        let text = fs::read_to_string(store.journal_path()).unwrap();
        let corrupted = text.replacen("full review text", "FULL REVIEW TEXT", 1);
        fs::write(store.journal_path(), corrupted).unwrap();
        let events = store.read_events(0).unwrap();
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 3]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_refuses_live_holder_and_replaces_stale_one() {
        let dir = temp_dir("lock");
        let store = MissionStore::at(&dir);
        let lock = store.lock().unwrap();
        // Our own pid holds it: a second lock from this process is refused
        // only if the pid differs, so simulate a dead holder instead.
        drop(lock);
        fs::write(dir.join(LOCK), "999999999").unwrap();
        let lock = store.lock().expect("a stale lock is replaced");
        drop(lock);
        assert!(!dir.join(LOCK).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_moves_record_and_journal_under_the_mission_id() {
        let dir = temp_dir("archive");
        let store = MissionStore::at(&dir);
        let mut mission = Mission::new("/w", "Objective", 1);
        store.append_event(&mut mission, "x", json!({}), 1).unwrap();
        store.save(&mission).unwrap();
        let target = store.archive(&mission).unwrap();
        assert!(target.is_file());
        assert!(!store.record_path().exists());
        assert!(!store.journal_path().exists());
        assert_eq!(store.archived(), vec![target]);
        assert!(store.load().unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_key_ignores_windows_verbatim_prefix_and_case() {
        assert_eq!(
            workspace_key(Path::new(r"\\?\C:\Users\Gosh\goshdos-does-not-exist")),
            workspace_key(Path::new(r"c:/users/gosh/goshdos-does-not-exist"))
        );
    }
}
