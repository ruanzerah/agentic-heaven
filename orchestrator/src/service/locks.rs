use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::errors::OrchestratorError;
use crate::util::now_utc;

/// Maximum time a merge queue entry may stay in `processing`
/// before being considered orphaned (process crashed mid-merge) and returning
/// to `queued` on the next recovery.
pub(super) const MERGE_PROCESSING_LEASE_SECS: u64 = 300;

/// Renews the `started_at` lease of the merge queue entry while the merge
/// is in progress. When leaving scope (including panic), stops the thread and
/// waits for it to finish; updates only the entry owned by the `claim_token`.
pub(super) struct MergeLeaseGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MergeLeaseGuard {
    pub(super) fn start(
        db_path: String,
        project_id: String,
        queue_id: i64,
        claim_token: String,
    ) -> Self {
        let interval = Duration::from_secs((MERGE_PROCESSING_LEASE_SECS / 3).max(1));
        Self::start_with_interval(db_path, project_id, queue_id, claim_token, interval)
    }

    pub(super) fn start_with_interval(
        db_path: String,
        project_id: String,
        queue_id: i64,
        claim_token: String,
        interval: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                std::thread::park_timeout(interval);
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = Connection::open(&db_path) else {
                    break;
                };
                let _ = conn.busy_timeout(Duration::from_secs(30));
                let now = now_utc();
                let _ = conn.execute(
                    "UPDATE merge_queue SET started_at = ?1 \
                     WHERE project_id = ?2 AND queue_id = ?3 AND status = 'processing' \
                     AND claim_token = ?4",
                    params![now, project_id, queue_id, claim_token],
                );
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MergeLeaseGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

/// Exclusive per-project file lock (flock) around all merge queue
/// processing. Guarantees exclusivity even if the SQLite lease expires while
/// the old process is still alive/paused: while the lock is held, another
/// execution does not recover or claim entries; if the process dies, the
/// kernel releases the lock and the next execution recovers `processing`.
pub(super) struct MergeQueueFileLock {
    file: fs::File,
}

impl MergeQueueFileLock {
    fn open_file(path: &Path) -> Result<fs::File, OrchestratorError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    OrchestratorError::new(
                        "internal_error",
                        format!("failed to create merge queue lock directory: {err}"),
                        500,
                    )
                })?;
            }
        }
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|err| {
                OrchestratorError::new(
                    "internal_error",
                    format!("failed to open merge queue lock: {err}"),
                    500,
                )
            })
    }

    /// Acquires the lock, blocking until active processing finishes. Used
    /// by mutations that need to serialize with an in-progress merge
    /// (push_observed/enqueue_merge/request_changes), so they never alter a
    /// `processing` entry of another live execution.
    pub(super) fn acquire(path: &Path) -> Result<Self, OrchestratorError> {
        let file = Self::open_file(path)?;
        use std::os::unix::io::AsRawFd;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire merge queue lock: {err}"),
                500,
            ));
        }
    }

    pub(super) fn try_acquire(path: &Path) -> Result<Option<Self>, OrchestratorError> {
        let file = Self::open_file(path)?;
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { file }));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire merge queue lock: {err}"),
                500,
            ))
        }
    }
}

impl Drop for MergeQueueFileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Exclusive per-project/branch file lock (flock) serializing external-effect
/// mutations (open_pr intent/remote/final commit and reconciliation) across
/// threads and processes (serve plus CLI reconcile-external-effects).
pub(super) struct ExternalEffectLock {
    file: fs::File,
}

impl ExternalEffectLock {
    pub(super) fn acquire(path: &Path) -> Result<Self, OrchestratorError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    OrchestratorError::new(
                        "internal_error",
                        format!("failed to create external effect lock directory: {err}"),
                        500,
                    )
                })?;
            }
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|err| {
                OrchestratorError::new(
                    "internal_error",
                    format!("failed to open external effect lock: {err}"),
                    500,
                )
            })?;
        use std::os::unix::io::AsRawFd;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire external effect lock: {err}"),
                500,
            ));
        }
    }
}

impl Drop for ExternalEffectLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Removes the temporary root-owned checkout used by CI even on loop error/panic;
/// it is never a worker-writable directory.
pub(super) struct CiCheckoutGuard {
    path: PathBuf,
}

impl CiCheckoutGuard {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(super) fn path_str(&self) -> String {
        self.path.to_string_lossy().to_string()
    }
}

impl Drop for CiCheckoutGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
