//! Single-instance guard for the recording process.
//!
//! Migration startup is serialized (#53), but nothing stopped two
//! recording processes from running side by side afterwards: both
//! would connect to Discord and run the auto-end scheduler and the
//! panel housekeeping twice. The guard takes an OS advisory lock on
//! a file next to the database for the whole lifetime of the
//! process. The lock is not a database transaction and holds no
//! database resources; the read-only view process never takes it, so
//! view restarts are unaffected.
//!
//! An OS file lock is released by the operating system when the
//! holding process ends — normally or by a crash — so no stale-lock
//! cleanup is ever needed after an abnormal exit.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

/// A held instance lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// The file the lock is held on.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The lock file for a database file: `<database>.lock` next to it.
pub fn lock_path_for(database_path: &Path) -> PathBuf {
    let mut path = database_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// Takes the instance lock for the database at `database_path`.
///
/// Fails without waiting when another recording process already
/// holds the lock. An in-memory database has no file to guard and is
/// skipped: it cannot be shared between processes anyway.
pub fn acquire(database_path: &Path) -> anyhow::Result<Option<InstanceLock>> {
    if database_path == Path::new(":memory:") {
        return Ok(None);
    }
    let path = lock_path_for(database_path);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open the instance lock file {}", path.display()))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => anyhow::anyhow!(
            "another recording process is already running for database {} \
             (instance lock {} is held); stop the other process before starting this one. \
             The lock is released automatically when that process ends, so if no other \
             process is running, simply retry",
            database_path.display(),
            path.display()
        ),
        std::fs::TryLockError::Error(error) => anyhow::Error::from(error).context(format!(
            "failed to lock the instance lock file {}",
            path.display()
        )),
    })?;
    // Record the holder for operators; the content is informational
    // only and is never used to decide whether the lock is stale.
    file.set_len(0).ok();
    writeln!(file, "pid {}", std::process::id()).ok();
    Ok(Some(InstanceLock { _file: file, path }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_on_the_same_database_fails_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("attendance.db");
        let first = acquire(&database).unwrap().unwrap();
        let error = acquire(&database).unwrap_err();
        assert!(
            format!("{error:#}").contains("already running"),
            "{error:#}"
        );
        drop(first);
        let _second = acquire(&database).unwrap().unwrap();
    }

    #[test]
    fn different_databases_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let _a = acquire(&dir.path().join("a.db")).unwrap().unwrap();
        let _b = acquire(&dir.path().join("b.db")).unwrap().unwrap();
    }

    #[test]
    fn in_memory_databases_are_skipped() {
        assert!(acquire(Path::new(":memory:")).unwrap().is_none());
    }

    #[test]
    fn lock_path_appends_lock_to_the_database_name() {
        assert_eq!(
            lock_path_for(Path::new("/data/attendance.db")),
            Path::new("/data/attendance.db.lock")
        );
    }
}
