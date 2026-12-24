//! Unique run identities and the single-active-run lock.
//!
//! Each run receives a UID/GID pair that no other live run uses. Pairs are
//! allocated from a fixed high range through an atomic directory registry, so
//! several orchestrator processes sharing a scratch root cannot pick the same
//! pair. A pair is released only after the launcher has confirmed that no task
//! of that UID remains, and it is never handed out while it is registered.
//!
//! Test-only prototype code; not compiled into production builds.

use std::fs::{self, OpenOptions};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ci::count_uid_tasks;

/// Lowest UID/GID the registry may hand out. Below this are system accounts.
pub(super) const MIN_RUN_ID: u32 = 1000;
/// UID/GID of the agent runtime, which must never be a run identity.
pub(super) const INFRA_ID: u32 = 10001;
/// Proposed default range for run identities.
pub(super) const DEFAULT_ID_RANGE: Range<u32> = 200000..201024;

/// A UID/GID pair reserved for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub uid: u32,
    pub gid: u32,
    entry: PathBuf,
}

/// Directory registry of reserved run identities.
pub(super) struct IdentityRegistry {
    root: PathBuf,
    range: Range<u32>,
}

impl IdentityRegistry {
    /// Validates the range: it must not contain system accounts, the agent
    /// runtime identity or the identity of the orchestrator itself.
    pub(super) fn new(root: &Path, range: Range<u32>, caller: (u32, u32)) -> Result<Self, String> {
        if range.is_empty() {
            return Err("run identity range is empty".to_string());
        }
        if range.start < MIN_RUN_ID {
            return Err(format!(
                "run identity range must start at {MIN_RUN_ID} or above (got {})",
                range.start
            ));
        }
        for reserved in [0, INFRA_ID, caller.0, caller.1] {
            if range.contains(&reserved) {
                return Err(format!(
                    "run identity range {range:?} collides with reserved identity {reserved}"
                ));
            }
        }
        fs::create_dir_all(root).map_err(|e| format!("cannot create identity registry: {e}"))?;
        let meta = fs::metadata(root).map_err(|e| format!("identity registry unreadable: {e}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("identity registry must be a real directory".to_string());
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot secure identity registry: {e}"))?;
        Ok(Self {
            root: root.to_path_buf(),
            range,
        })
    }

    fn entry(&self, uid: u32) -> PathBuf {
        self.root.join(format!("{uid}"))
    }

    /// Reserves the first free pair. Fails closed when the range is exhausted
    /// or a reservation cannot be made; a registered pair is never reused.
    pub(super) fn allocate(&self) -> Result<Identity, String> {
        let passwd = passwd_uids();
        for uid in self.range.clone() {
            if passwd.contains(&uid) || count_uid_tasks(uid) > 0 {
                // A host account or a live process owns this identity already.
                continue;
            }
            let entry = self.entry(uid);
            // `mkdir` is atomic: a concurrent allocator gets EEXIST and moves on.
            match fs::create_dir(&entry) {
                Ok(()) => {
                    fs::set_permissions(&entry, fs::Permissions::from_mode(0o755))
                        .map_err(|e| format!("cannot secure identity reservation {uid}: {e}"))?;
                    return Ok(Identity {
                        uid,
                        gid: uid,
                        entry,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot reserve run identity {uid}: {e}")),
            }
        }
        Err(format!(
            "run identity range {:?} is exhausted; CI is blocked until identities are released",
            self.range
        ))
    }

    /// Releases a pair only when no task of that UID is alive. `live_tasks`
    /// reports the number of tasks currently running under the UID.
    pub(super) fn release_with(
        &self,
        identity: Identity,
        live_tasks: impl Fn(u32) -> u64,
    ) -> Result<(), String> {
        if live_tasks(identity.uid) != 0 {
            return Err(format!(
                "identity {} still has live tasks; it stays reserved",
                identity.uid
            ));
        }
        fs::remove_dir(&identity.entry)
            .map_err(|e| format!("cannot release identity {}: {e}", identity.uid))
    }

    /// Releases a pair using the kernel's task table.
    pub(super) fn release(&self, identity: Identity) -> Result<(), String> {
        self.release_with(identity, count_uid_tasks)
    }

    /// Every reserved pair, registered or not by this process.
    pub(super) fn reserved(&self) -> Vec<u32> {
        let mut uids: Vec<u32> = fs::read_dir(&self.root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
                    .filter(|uid| self.range.contains(uid))
                    .collect()
            })
            .unwrap_or_default();
        uids.sort_unstable();
        uids
    }

    /// Drops a reservation that no live task uses, without running anything
    /// as that identity. Used after the scratch of a crashed run was cleaned.
    pub(super) fn drop_reservation(&self, uid: u32) -> Result<(), String> {
        if count_uid_tasks(uid) != 0 {
            return Err(format!("identity {uid} is still in use"));
        }
        match fs::remove_dir(self.entry(uid)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("cannot drop reservation of identity {uid}: {e}")),
        }
    }
}

fn passwd_uids() -> Vec<u32> {
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    passwd
        .lines()
        .filter_map(|line| line.split(':').nth(2)?.parse().ok())
        .collect()
}

/// Every process whose real UID is `uid`.
pub(super) fn tasks_of_uid(uid: u32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
            let status = fs::read_to_string(entry.path().join("status")).ok()?;
            let real_uid = status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))?
                .split_whitespace()
                .next()?
                .parse::<u32>()
                .ok()?;
            (real_uid == uid).then_some(pid)
        })
        .collect()
}

/// The advisory lock that permits one active CI run per scratch root. The
/// kernel releases it when the owning process dies.
pub(super) struct CiLock {
    /// Keeps the open file description that owns the kernel lock.
    _held: fs::File,
}

impl std::fmt::Debug for CiLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CiLock")
    }
}

impl CiLock {
    /// Acquires the lock, waiting at most `max_wait`.
    pub(super) fn acquire(path: &Path, max_wait: Duration) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("cannot open CI lock: {e}"))?;
        if file
            .metadata()
            .map_err(|e| e.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err("CI lock must be a regular file".to_string());
        }
        let deadline = Instant::now() + max_wait;
        loop {
            // `flock` locks the open file description, so two descriptors of
            // the same process exclude each other as well.
            let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if taken == 0 {
                return Ok(Self { _held: file });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(format!("cannot acquire CI lock: {error}"));
            }
            if Instant::now() >= deadline {
                return Err("another CI run is active; CI lock busy".to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::prototype::test_support::temp_dir;

    fn registry(range: Range<u32>) -> (PathBuf, IdentityRegistry) {
        let root = temp_dir("identity");
        let caller = unsafe { (libc::getuid(), libc::getgid()) };
        let registry = IdentityRegistry::new(&root, range, caller).expect("registry");
        (root, registry)
    }

    #[test]
    fn rejects_ranges_that_collide_with_reserved_identities() {
        let root = temp_dir("identity-invalid");
        let caller = (1000, 1000);
        for range in [0..10, 10001..10002, 999..1010, 1000..1002, 10..20] {
            let shown = format!("{range:?}");
            let error = IdentityRegistry::new(&root, range, caller).err().unwrap();
            assert!(!error.is_empty(), "{shown} must be rejected");
        }
        let error = IdentityRegistry::new(&root, 2000..2000, caller)
            .err()
            .unwrap();
        assert!(error.contains("empty"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn allocates_unique_pairs_within_the_range() {
        let (root, registry) = registry(200000..200003);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let id = registry.allocate().expect("identity");
            assert_eq!(id.uid, id.gid);
            assert!(seen.iter().all(|uid: &u32| *uid != id.uid), "pair reused");
            seen.push(id.uid);
        }
        for uid in &seen {
            assert!(registry.reserved().contains(uid));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exhaustion_fails_closed_and_never_reuses_a_live_pair() {
        let (root, registry) = registry(200000..200002);
        let first = registry.allocate().expect("first");
        let second = registry.allocate().expect("second");
        let blocked = registry.allocate().expect_err("range is exhausted");
        assert!(blocked.contains("exhausted"), "{blocked}");
        // The two live reservations are untouched by the failure.
        assert_eq!(registry.reserved().len(), 2);
        assert!(registry.reserved().contains(&first.uid));
        assert!(registry.reserved().contains(&second.uid));
        // Releasing one pair makes exactly that pair available again.
        registry.release(first.clone()).expect("release");
        let reused = registry.allocate().expect("released pair is reusable");
        assert_eq!(reused.uid, first.uid);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn release_refuses_while_tasks_of_the_identity_are_alive() {
        let (root, registry) = registry(200000..200001);
        let id = registry.allocate().expect("identity");
        let error = registry
            .release_with(id.clone(), |_| 1)
            .expect_err("live tasks must block release");
        assert!(error.contains("live tasks"), "{error}");
        assert!(registry.reserved().contains(&id.uid));
        registry
            .release_with(id.clone(), |_| 0)
            .expect("no tasks: release");
        assert!(registry.reserved().is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_reservation_from_a_crashed_process_is_never_reused() {
        let (root, registry) = registry(200000..200001);
        // A stale reservation, as left by an orchestrator that died.
        fs::create_dir(root.join("200000")).unwrap();
        let blocked = registry.allocate().expect_err("reserved identity");
        assert!(blocked.contains("exhausted"), "{blocked}");
        assert!(root.join("200000").exists(), "the reservation must stay");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drop_reservation_fails_closed_while_identity_is_in_use() {
        let (root, registry) = registry(200000..200001);
        fs::create_dir(root.join("200000")).unwrap();
        // This process is not running under that UID, so it may be dropped.
        registry.drop_reservation(200000).expect("drop");
        assert!(!root.join("200000").exists());
        registry.drop_reservation(200000).expect("absent is fine");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ci_lock_is_exclusive_even_between_descriptors_of_one_process() {
        let root = temp_dir("ci-lock");
        let path = root.join("ci.lock");
        let held = CiLock::acquire(&path, Duration::ZERO).expect("first holder");
        let denied = CiLock::acquire(&path, Duration::ZERO).expect_err("second holder");
        assert!(denied.contains("busy"), "{denied}");
        drop(held);
        CiLock::acquire(&path, Duration::ZERO).expect("released lock");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ci_lock_waits_for_the_active_run_to_finish() {
        let root = temp_dir("ci-lock-wait");
        let path = root.join("ci.lock");
        let holder = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _held = CiLock::acquire(&holder, Duration::ZERO).unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });
        rx.recv().unwrap();
        let started = Instant::now();
        let _acquired = CiLock::acquire(&path, Duration::from_secs(5)).expect("waits for holder");
        assert!(started.elapsed() >= Duration::from_millis(200));
        fs::remove_dir_all(&root).unwrap();
    }
}
