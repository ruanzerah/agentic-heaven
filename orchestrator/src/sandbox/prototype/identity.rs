//! Unique run identities and the single-active-run lock.
//!
//! Each run receives a UID/GID pair that no other live run uses. Pairs are
//! allocated from a fixed high range through an atomic directory registry, so
//! several orchestrator processes sharing a scratch root cannot pick the same
//! pair. A pair is released only after the launcher has confirmed that no task
//! of that UID remains, and it is never handed out while it is registered.
//!
//! Every answer about the system ("does this UID have tasks?", "is it a host
//! account?") fails closed: when the kernel's process table or the account
//! file cannot be read, the registry refuses to allocate or release rather than
//! assume that nothing is there.
//!
//! Test-only prototype code; not compiled into production builds.

use std::fs::{self, OpenOptions};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Lowest UID/GID the registry may hand out. Below this are system accounts.
pub(super) const MIN_RUN_ID: u32 = 1000;
/// UID/GID of the agent runtime, which must never be a run identity.
pub(super) const INFRA_ID: u32 = 10001;
/// Proposed default range for run identities.
pub(super) const DEFAULT_ID_RANGE: Range<u32> = 200000..201024;
/// Content of the marker file that identifies a reservation written by this
/// launcher.
const MARKER: &str = "agentic-heaven-sandbox run identity v1";
const MARKER_FILE: &str = "run-identity";

/// A UID/GID pair reserved for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub uid: u32,
    pub gid: u32,
    entry: PathBuf,
}

/// A registry entry inside the configured range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reservation {
    pub uid: u32,
    /// The entry was created by this launcher: real directory and marker
    /// file, both owned by the launcher.
    pub proven: bool,
}

/// Directory registry of reserved run identities.
pub(super) struct IdentityRegistry {
    root: PathBuf,
    range: Range<u32>,
}

/// Reports how many tasks run under a UID. Any error means "unknown".
pub(super) type TaskCount<'a> = &'a dyn Fn(u32) -> Result<u64, String>;

/// Lists the UIDs of host accounts. Any error means "unknown".
pub(super) type Passwd<'a> = &'a dyn Fn() -> Result<Vec<u32>, String>;

impl IdentityRegistry {
    /// Validates the range: it must not contain system accounts, the agent
    /// runtime identity or the identity of the orchestrator itself. The
    /// registry root must be a real directory owned by the caller that other
    /// users cannot write to; otherwise anyone could forge reservations.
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
        // Created with restrictive permissions; an existing directory keeps its
        // mode and must already be private (never silently "fixed").
        match fs::DirBuilder::new().mode(0o755).create(root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create identity registry: {e}")),
        }
        require_private_dir(root, caller.0).map_err(|e| format!("identity registry: {e}"))?;
        Ok(Self {
            root: root.to_path_buf(),
            range,
        })
    }

    fn entry(&self, uid: u32) -> PathBuf {
        self.root.join(format!("{uid}"))
    }

    /// True when `uid` may be handed to a run: inside the configured range
    /// and not the launcher's own identity.
    pub(super) fn allows(&self, uid: u32) -> bool {
        self.range.contains(&uid) && uid != unsafe { libc::getuid() }
    }

    /// Reserves the first free pair. Fails closed when the range is exhausted,
    /// a reservation cannot be made, or the system state cannot be read; a
    /// registered pair is never reused.
    pub(super) fn allocate(&self) -> Result<Identity, String> {
        self.allocate_with(&uid_task_count, &passwd_uids)
    }

    /// [`Self::allocate`] with the system facts supplied by the caller.
    pub(super) fn allocate_with(
        &self,
        live_tasks: TaskCount<'_>,
        passwd: Passwd<'_>,
    ) -> Result<Identity, String> {
        let passwd = passwd()?;
        for uid in self.range.clone() {
            if passwd.contains(&uid) {
                // A host account owns this identity already.
                continue;
            }
            if live_tasks(uid)? != 0 {
                // A process that is not registered here owns it already.
                continue;
            }
            let entry = self.entry(uid);
            // `mkdir` is atomic: a concurrent allocator gets EEXIST and moves on.
            match fs::create_dir(&entry) {
                Ok(()) => {
                    let written = (|| -> std::io::Result<()> {
                        fs::set_permissions(&entry, fs::Permissions::from_mode(0o755))?;
                        fs::write(entry.join(MARKER_FILE), marker_content(uid))
                    })();
                    if let Err(e) = written {
                        // The entry stays reserved: a half-written reservation
                        // is never reused and is not reclaimed automatically.
                        return Err(format!("cannot record run identity {uid}: {e}"));
                    }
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

    /// Releases a pair only when the caller confirms that no task of that
    /// UID is alive. An unknown task count keeps the pair reserved.
    pub(super) fn release_with(
        &self,
        identity: Identity,
        live_tasks: TaskCount<'_>,
    ) -> Result<(), String> {
        match live_tasks(identity.uid) {
            Ok(0) => {}
            Ok(n) => {
                return Err(format!(
                    "identity {} still has {n} live task(s); it stays reserved",
                    identity.uid
                ))
            }
            Err(e) => {
                return Err(format!(
                    "identity {} cannot be released: task count unknown ({e})",
                    identity.uid
                ))
            }
        }
        remove_reservation(&identity.entry, identity.uid)
    }

    /// Releases a pair using the kernel's task table.
    pub(super) fn release(&self, identity: Identity) -> Result<(), String> {
        self.release_with(identity, &uid_task_count)
    }

    /// Every registry entry inside the configured range, with a flag telling
    /// whether this launcher wrote it. Entries that cannot be inspected are
    /// reported as not proven; nothing may be reclaimed from those.
    pub(super) fn reservations(&self) -> Result<Vec<Reservation>, String> {
        let entries =
            fs::read_dir(&self.root).map_err(|e| format!("cannot read identity registry: {e}"))?;
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read identity registry: {e}"))?;
            let name = entry.file_name();
            let Some(uid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if self.range.contains(&uid) {
                found.push(Reservation {
                    uid,
                    proven: self.is_proven(uid).unwrap_or(false),
                });
            }
        }
        found.sort_by_key(|r| r.uid);
        Ok(found)
    }

    /// True only when the entry is a real directory with the launcher's marker
    /// file, both owned by the launcher.
    pub(super) fn is_proven(&self, uid: u32) -> Result<bool, String> {
        let owner = unsafe { libc::getuid() };
        let entry = self.entry(uid);
        let meta = fs::symlink_metadata(&entry)
            .map_err(|e| format!("cannot inspect identity reservation {uid}: {e}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() || meta.uid() != owner {
            return Ok(false);
        }
        let marker = entry.join(MARKER_FILE);
        let meta = match fs::symlink_metadata(&marker) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("cannot inspect marker of identity {uid}: {e}")),
        };
        if !meta.file_type().is_file() || meta.uid() != owner {
            return Ok(false);
        }
        let content = fs::read_to_string(&marker)
            .map_err(|e| format!("cannot read marker of identity {uid}: {e}"))?;
        Ok(content == marker_content(uid))
    }

    /// Drops a reservation that no live task uses, without running anything
    /// as that identity. Used after the scratch of a crashed run was cleaned.
    pub(super) fn drop_reservation(&self, uid: u32) -> Result<(), String> {
        match uid_task_count(uid) {
            Ok(0) => {}
            Ok(n) => return Err(format!("identity {uid} is still in use by {n} task(s)")),
            Err(e) => return Err(format!("identity {uid} cannot be dropped: {e}")),
        }
        remove_reservation(&self.entry(uid), uid)
    }
}

/// Removes the marker file and then the reservation directory, which must hold
/// nothing else.
fn remove_reservation(entry: &Path, uid: u32) -> Result<(), String> {
    match fs::remove_file(entry.join(MARKER_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot remove marker of identity {uid}: {e}")),
    }
    match fs::remove_dir(entry) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot release identity {uid}: {e}")),
    }
}

fn marker_content(uid: u32) -> String {
    format!("{MARKER}\nuid={uid}\ngid={uid}\n")
}

/// The directory must be real (not a symbolic link), owned by `owner` and not
/// writable by group or others, so no other user can inject entries.
pub(super) fn require_private_dir(path: &Path, owner: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} must be a real directory", path.display()));
    }
    if meta.uid() != owner {
        return Err(format!(
            "{} must be owned by UID {owner}, not {}",
            path.display(),
            meta.uid()
        ));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(format!(
            "{} must not be writable by group or others",
            path.display()
        ));
    }
    Ok(())
}

/// Lists the UIDs of host accounts. An unreadable account file is an error:
/// without it a host account could be mistaken for a free run identity.
pub(super) fn passwd_uids() -> Result<Vec<u32>, String> {
    let passwd = fs::read_to_string("/etc/passwd")
        .map_err(|e| format!("cannot read /etc/passwd to check host accounts: {e}"))?;
    let mut uids: Vec<u32> = passwd
        .lines()
        .filter_map(|line| line.split(':').nth(2)?.parse().ok())
        .collect();
    uids.sort_unstable();
    Ok(uids)
}

/// Every process whose real UID is `uid`. A process that disappears while it
/// is being inspected is skipped; any other failure to read the process table
/// is an error, because "no tasks found" must never mean "could not look".
pub(super) fn scan_uid_tasks(uid: u32) -> Result<Vec<i32>, String> {
    let entries = fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))?;
    let mut tasks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read /proc: {e}"))?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let status = match fs::read_to_string(entry.path().join("status")) {
            Ok(status) => status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read /proc/{pid}/status: {e}")),
        };
        let real_uid = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|uid| uid.parse::<u32>().ok())
            .ok_or_else(|| format!("/proc/{pid}/status has no real UID"))?;
        if real_uid == uid {
            tasks.push(pid);
        }
    }
    Ok(tasks)
}

/// Number of tasks running under `uid`; see [`scan_uid_tasks`].
pub(super) fn uid_task_count(uid: u32) -> Result<u64, String> {
    Ok(scan_uid_tasks(uid)?.len() as u64)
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
    /// Acquires the lock, waiting at most `max_wait`. The lock file must be a
    /// regular file, not a symbolic link.
    pub(super) fn acquire(path: &Path, max_wait: Duration) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("cannot open CI lock: {e}"))?;
        // `O_NOFOLLOW` refuses a symbolic link in place of the lock file.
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

    fn no_tasks(_: u32) -> Result<u64, String> {
        Ok(0)
    }

    fn no_accounts() -> Result<Vec<u32>, String> {
        Ok(Vec::new())
    }

    fn reserved(registry: &IdentityRegistry) -> Vec<u32> {
        registry
            .reservations()
            .expect("list reservations")
            .into_iter()
            .map(|r| r.uid)
            .collect()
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
    fn rejects_a_registry_root_that_is_a_symlink_or_writable_by_others() {
        let base = temp_dir("identity-unsafe");
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let caller = unsafe { (libc::getuid(), libc::getgid()) };
        let error = IdentityRegistry::new(&link, 200000..200001, caller)
            .err()
            .unwrap();
        assert!(error.contains("real directory"), "{error}");
        assert_eq!(
            fs::symlink_metadata(&real).unwrap().permissions().mode() & 0o777,
            0o755,
            "the symlink target was changed"
        );
        let open = base.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let error = IdentityRegistry::new(&open, 200000..200001, caller)
            .err()
            .unwrap();
        assert!(error.contains("writable by group or others"), "{error}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn allocates_unique_pairs_within_the_range() {
        let (root, registry) = registry(200000..200003);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let id = registry.allocate().expect("identity");
            assert_eq!(id.uid, id.gid);
            assert!(seen.iter().all(|uid: &u32| *uid != id.uid), "pair reused");
            assert!(
                registry.is_proven(id.uid).unwrap(),
                "own reservations are proven"
            );
            seen.push(id.uid);
        }
        assert_eq!(reserved(&registry), seen);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exhaustion_fails_closed_and_never_reuses_a_live_pair() {
        let (root, registry) = registry(200000..200002);
        let first = registry.allocate().expect("first");
        let second = registry.allocate().expect("second");
        let blocked = registry.allocate().expect_err("range is exhausted");
        assert!(blocked.contains("exhausted"), "{blocked}");
        assert_eq!(reserved(&registry).len(), 2);
        assert!(reserved(&registry).contains(&first.uid));
        assert!(reserved(&registry).contains(&second.uid));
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
            .release_with(id.clone(), &|_| Ok(1))
            .expect_err("live tasks must block release");
        assert!(error.contains("live task"), "{error}");
        assert!(reserved(&registry).contains(&id.uid));
        registry
            .release_with(id.clone(), &no_tasks)
            .expect("release");
        assert!(reserved(&registry).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    /// An unreadable process table is not "no tasks": nothing is released or
    /// allocated while the kernel's answer is unknown.
    #[test]
    fn an_unknown_task_count_fails_closed() {
        let (root, registry) = registry(200000..200001);
        let id = registry.allocate().expect("identity");
        let unknown = |_: u32| Err("cannot list /proc".to_string());
        let error = registry
            .release_with(id, &unknown)
            .expect_err("unknown task count must block release");
        assert!(error.contains("unknown"), "{error}");
        assert_eq!(reserved(&registry), vec![200000], "reservation must stay");

        let (other_root, other) = super::tests::registry(200001..200002);
        let error = other
            .allocate_with(&unknown, &no_accounts)
            .expect_err("unknown task count must block allocation");
        assert!(error.contains("cannot list /proc"), "{error}");
        assert!(reserved(&other).is_empty(), "nothing was reserved");
        let error = other
            .allocate_with(&no_tasks, &|| Err("no account list".to_string()))
            .expect_err("unknown host accounts must block allocation");
        assert!(error.contains("account list"), "{error}");
        assert!(reserved(&other).is_empty());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&other_root).unwrap();
    }

    /// A host account inside the range is never handed out.
    #[test]
    fn allocation_skips_host_accounts() {
        let (root, registry) = registry(200000..200003);
        let id = registry
            .allocate_with(&no_tasks, &|| Ok(vec![200000, 200002]))
            .expect("identity");
        assert_eq!(id.uid, 200001);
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
    fn only_reservations_written_by_the_launcher_are_proven() {
        let (root, registry) = registry(200000..200003);
        let own = registry.allocate().expect("identity");
        // An entry without the marker file.
        fs::create_dir(root.join("200001")).unwrap();
        // An entry whose marker names another identity.
        fs::create_dir(root.join("200002")).unwrap();
        fs::write(
            root.join("200002").join(MARKER_FILE),
            marker_content(200001),
        )
        .unwrap();
        let found = registry.reservations().expect("reservations");
        assert_eq!(
            found,
            vec![
                Reservation {
                    uid: own.uid,
                    proven: true
                },
                Reservation {
                    uid: 200001,
                    proven: false
                },
                Reservation {
                    uid: 200002,
                    proven: false
                },
            ]
        );
        // The own entry is proven; entries outside the range are not listed.
        assert!(registry.is_proven(own.uid).unwrap());
        assert!(!registry.is_proven(200001).unwrap());
        assert!(!registry.is_proven(200002).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_symlinked_reservation_is_not_proven_and_is_not_followed() {
        let (root, registry) = registry(200000..200001);
        let decoy = temp_dir("identity-decoy");
        fs::write(decoy.join(MARKER_FILE), marker_content(200000)).unwrap();
        std::os::unix::fs::symlink(&decoy, root.join("200000")).unwrap();
        assert!(!registry.is_proven(200000).unwrap());
        let found = registry.reservations().expect("reservations");
        assert_eq!(
            found,
            vec![Reservation {
                uid: 200000,
                proven: false
            }]
        );
        assert!(
            decoy.join(MARKER_FILE).exists(),
            "the decoy was not touched"
        );
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&decoy).unwrap();
    }

    #[test]
    fn only_identities_inside_the_range_may_be_signalled() {
        let (root, registry) = registry(200000..200002);
        assert!(registry.allows(200000));
        assert!(registry.allows(200001));
        // Below the range, above it, and the launcher's own identity.
        assert!(!registry.allows(1000));
        assert!(!registry.allows(200002));
        assert!(!registry.allows(0));
        assert!(!registry.allows(unsafe { libc::getuid() }));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drop_reservation_removes_only_the_reservation() {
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
    fn ci_lock_refuses_a_symbolic_link_as_lock_file() {
        let base = temp_dir("ci-lock-symlink");
        let decoy = base.join("decoy");
        fs::write(&decoy, b"do not lock").unwrap();
        let link = base.join("ci.lock");
        std::os::unix::fs::symlink(&decoy, &link).unwrap();
        let error = CiLock::acquire(&link, Duration::ZERO).expect_err("symlink refused");
        assert!(error.contains("cannot open CI lock"), "{error}");
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "do not lock");
        fs::remove_dir_all(&base).unwrap();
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
