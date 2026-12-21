//! A cross-process lock around edits of a shared configuration file, so two
//! GoshCoder processes never interleave a read-modify-write of `advisor.json`
//! or `team.json`.
//!
//! The guard is `!Send` on purpose: the lock belongs to the thread that took
//! it, and a thread never takes it twice (the second attempt fails instead of
//! deadlocking against itself).

use std::{
    cell::Cell,
    fs::{self, File},
    marker::PhantomData,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

const LOCK_FILE: &str = "config-edit.lock";
const WAIT: Duration = Duration::from_secs(10);

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Held while a configuration file is being edited.
pub struct EditLockGuard {
    file: Option<File>,
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for EditLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Whether this thread holds an edit lock already.
pub fn is_edit_lock_active_on_current_thread() -> bool {
    DEPTH.with(|d| d.get() > 0)
}

/// Locks edits of the files next to `config_path`. An empty path locks
/// nothing on disk (tests and detached runtimes) but still counts as held.
pub fn lock_edit(config_path: &Path) -> Result<EditLockGuard, String> {
    if is_edit_lock_active_on_current_thread() {
        return Err("refusing a nested configuration edit lock on the same thread".to_owned());
    }
    if config_path.as_os_str().is_empty() {
        DEPTH.with(|d| d.set(d.get() + 1));
        return Ok(EditLockGuard {
            file: None,
            _not_send: PhantomData,
        });
    }
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let lock_path = parent.join(LOCK_FILE);
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= WAIT {
                    return Err(format!(
                        "another GoshCoder process is editing the configuration ({} is locked)",
                        lock_path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", lock_path.display()));
            }
        }
    }
    DEPTH.with(|d| d.set(d.get() + 1));
    Ok(EditLockGuard {
        file: Some(file),
        _not_send: PhantomData,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_lock_on_one_thread_is_refused_and_released_on_drop() {
        let dir = std::env::temp_dir().join(format!("goshcoder-file-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("advisor.json");
        let guard = lock_edit(&path).expect("first lock");
        assert!(is_edit_lock_active_on_current_thread());
        assert!(lock_edit(&path).is_err(), "nested lock refused");
        drop(guard);
        assert!(!is_edit_lock_active_on_current_thread());
        let again = lock_edit(&path).expect("lock again after release");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_path_counts_without_touching_disk() {
        let guard = lock_edit(Path::new("")).expect("detached lock");
        assert!(is_edit_lock_active_on_current_thread());
        drop(guard);
        assert!(!is_edit_lock_active_on_current_thread());
    }
}
