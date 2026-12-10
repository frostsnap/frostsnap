//! Opens the app's data directory, one process at a time.
//!
//! Each coordinator keeps the mutation log in memory and appends to the database without
//! reloading, so a second process on the same directory could lose or interleave writes.

use anyhow::Context as _;
use std::{
    error::Error,
    fmt,
    fs::{File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tracing::{event, Level};

const DB_FILE_NAME: &str = "frostsnap.sqlite";

/// Only the OS lock on this file matters. The file stays behind after the process exits, and a
/// leftover file blocks nobody.
const LOCK_FILE_NAME: &str = "frostsnap.lock";

/// The directories this process has locked. Nothing removes them, so each lock lasts until the
/// process exits.
static HELD: Mutex<Vec<DataDirLock>> = Mutex::new(Vec::new());

/// Opens the app database in `dir`, after locking `dir` for the rest of the process.
pub fn open_db(dir: &Path) -> anyhow::Result<rusqlite::Connection> {
    lock_for_process(dir)?;
    let db_file = dir.join(DB_FILE_NAME);
    event!(
        Level::INFO,
        path = db_file.display().to_string(),
        "initializing database"
    );
    rusqlite::Connection::open(&db_file).with_context(|| {
        event!(
            Level::ERROR,
            path = db_file.display().to_string(),
            "failed to load database"
        );
        format!("failed to load database from {}", db_file.display())
    })
}

/// Locks `dir` for the rest of the process.
///
/// The lock keeps other processes out, and a second load inside this process gets through. A
/// Flutter hot restart reruns `main` in the same process, so a directory this process already
/// holds counts as locked. Callers pass the same spelling of `dir` each time, because a different
/// spelling would look like another process.
pub fn lock_for_process(dir: &Path) -> Result<(), LockError> {
    let mut held = HELD.lock().unwrap();
    if !held.iter().any(|lock| lock.dir == dir) {
        held.push(DataDirLock::acquire(dir)?);
    }
    Ok(())
}

/// An exclusive lock on a data directory. The OS releases it when this drops or when the process
/// exits, crashes included.
#[derive(Debug)]
struct DataDirLock {
    dir: PathBuf,
    _file: File,
}

impl DataDirLock {
    fn acquire(dir: &Path) -> Result<Self, LockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE_NAME))
            .map_err(LockError::Io)?;
        match try_lock(&file) {
            Ok(()) => Ok(Self {
                dir: dir.to_path_buf(),
                _file: file,
            }),
            Err(TryLockError::WouldBlock) => Err(LockError::InUse),
            Err(TryLockError::Error(e)) => Err(LockError::Io(e)),
        }
    }
}

#[cfg(not(target_os = "android"))]
fn try_lock(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

/// Rust 1.95's `File::try_lock` reports `Unsupported` on Android. Android runs the app in one
/// process, and `lock_for_process` already covers repeat opens inside a process, so no second
/// process exists to keep out.
#[cfg(target_os = "android")]
fn try_lock(_file: &File) -> Result<(), TryLockError> {
    Ok(())
}

#[derive(Debug)]
pub enum LockError {
    /// Another process holds the lock.
    InUse,
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("another Frostsnap process has this data directory open"),
            Self::Io(_) => f.write_str("couldn't lock the data directory"),
        }
    }
}

impl Error for LockError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InUse => None,
            Self::Io(e) => Some(e),
        }
    }
}

/// Android skips the OS lock, so these tests only run where the lock exists.
#[cfg(all(test, not(target_os = "android")))]
mod test {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::{MutexGuard, PoisonError},
    };

    /// Set in the child process that `open_waits_for_the_holding_process_to_die` spawns.
    const HOLDER_DIR_ENV: &str = "FROSTSNAP_TEST_DATA_DIR_HOLDER";
    const HOLDING: &str = "holding the data directory";

    /// A spawned child shares this process's open files until it execs, so a lock dropped during
    /// a spawn stays held a moment longer. The tests here take turns to keep that race away.
    fn take_turn() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Kills the child when dropped, so a failing test never leaves it parked.
    struct Holder(Child);

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn is_in_use(result: anyhow::Result<rusqlite::Connection>) -> bool {
        matches!(
            result.err().and_then(|e| e.downcast::<LockError>().ok()),
            Some(LockError::InUse)
        )
    }

    #[test]
    fn second_lock_waits_for_the_first_to_drop() {
        let _turn = take_turn();
        let dir = tempfile::tempdir().unwrap();
        let first = DataDirLock::acquire(dir.path()).unwrap();
        assert!(matches!(
            DataDirLock::acquire(dir.path()),
            Err(LockError::InUse)
        ));
        drop(first);
        DataDirLock::acquire(dir.path()).unwrap();
    }

    #[test]
    fn this_process_can_open_its_directory_again() {
        let _turn = take_turn();
        let dir = tempfile::tempdir().unwrap();
        open_db(dir.path()).unwrap();
        open_db(dir.path()).unwrap();
        assert!(matches!(
            DataDirLock::acquire(dir.path()),
            Err(LockError::InUse)
        ));
    }

    /// Runs this test again as a child process that opens the directory, then kills the child the
    /// way a crash would end the app.
    #[test]
    fn open_waits_for_the_holding_process_to_die() {
        if let Some(dir) = std::env::var_os(HOLDER_DIR_ENV) {
            let _db = open_db(Path::new(&dir)).unwrap();
            println!("{HOLDING}");
            loop {
                std::thread::park();
            }
        }

        let _turn = take_turn();
        let dir = tempfile::tempdir().unwrap();
        let mut holder = Holder(
            Command::new(std::env::current_exe().unwrap())
                .args(["open_waits_for_the_holding_process_to_die", "--nocapture"])
                .env(HOLDER_DIR_ENV, dir.path())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let holder_stdout = BufReader::new(holder.0.stdout.take().unwrap());
        let holding = holder_stdout
            .lines()
            .any(|line| line.unwrap().contains(HOLDING));
        assert!(holding, "the child exited before it opened the directory");

        let second_open = open_db(dir.path());
        drop(holder);
        assert!(is_in_use(second_open));
        open_db(dir.path()).unwrap();
    }
}
