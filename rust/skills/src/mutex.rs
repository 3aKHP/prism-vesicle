use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError as SyncTryLockError},
    thread,
    time::{Duration, Instant},
};

const MUTEX_TIMEOUT: Duration = Duration::from_secs(10);
const MUTEX_RETRY: Duration = Duration::from_millis(50);

fn in_process_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn path_mutex(lock_path: &Path) -> Arc<Mutex<()>> {
    let key = match (lock_path.parent(), lock_path.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|canonical| canonical.join(name))
            .unwrap_or_else(|_| lock_path.to_path_buf()),
        _ => lock_path.to_path_buf(),
    };
    let mut map = in_process_locks().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// Cross-process and in-process exclusive advisory file lock.
///
/// Uses the OS advisory file lock (`std::fs::File::try_lock`), which the kernel
/// releases automatically on process exit or crash without stale-lock guessing.
/// Both the in-process guard and the OS lock share one timeout deadline.
pub fn with_file_mutex<T, E>(
    lock_path: &Path,
    locked_message: &str,
    timeout: Duration,
    critical: impl FnOnce() -> Result<T, E>,
) -> Result<T, E>
where
    E: From<String>,
{
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|error| E::from(error.to_string()))?;
    }
    let deadline = Instant::now() + timeout;
    let local = path_mutex(lock_path);
    let _local_guard = acquire_local_lock(&local, locked_message, deadline).map_err(E::from)?;
    let file = acquire_os_lock(lock_path, locked_message, deadline).map_err(E::from)?;
    let result = critical();
    let _ = file.unlock();
    result
}

pub fn with_default_file_mutex<T, E>(
    lock_path: &Path,
    locked_message: &str,
    critical: impl FnOnce() -> Result<T, E>,
) -> Result<T, E>
where
    E: From<String>,
{
    with_file_mutex(lock_path, locked_message, MUTEX_TIMEOUT, critical)
}

fn acquire_local_lock<'a>(
    mutex: &'a Mutex<()>,
    locked_message: &str,
    deadline: Instant,
) -> Result<MutexGuard<'a, ()>, String> {
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(SyncTryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(SyncTryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(locked_message.to_owned());
                }
                thread::sleep(MUTEX_RETRY);
            }
        }
    }
}

fn acquire_os_lock(
    lock_path: &Path,
    locked_message: &str,
    deadline: Instant,
) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|error| error.to_string())?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(locked_message.to_owned());
                }
                thread::sleep(MUTEX_RETRY);
            }
            Err(TryLockError::Error(error)) => return Err(error.to_string()),
        }
    }
}
