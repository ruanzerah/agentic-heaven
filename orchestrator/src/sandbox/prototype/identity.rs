//! Unique run identities and the single-active-run lock.
//!
//! Each run receives a UID/GID pair that no other live run uses. Pairs are
//! allocated from a fixed high range through an atomic directory registry, so
//! several orchestrator processes sharing a scratch root cannot pick the same
//! pair. A pair is released only after the launcher has confirmed that no task
//! of that UID remains, and it is never handed out while it is registered.
//! Released pairs are handed out again in round-robin order, so two runs in a
//! row receive different pairs as long as the range holds a pair that no run
//! used since the order last wrapped around.
//!
//! Every answer about the system ("does this UID have tasks?", "does this
//! ID belong to a host account?") fails closed: when the kernel's process
//! table cannot be read or the account databases cannot be asked, the
//! registry refuses to allocate or release rather than assume that nothing
//! is there. Account databases are asked through the name service switch, so
//! accounts that exist only in a directory service count as well.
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
/// Name of the file that records the identity handed out last. It only
/// steers the order in which pairs are handed out.
const POSITION_FILE: &str = "next-identity";

/// A UID/GID pair reserved for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub uid: u32,
    pub gid: u32,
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

/// The account databases of the host, for one numeric ID. `Ok(true)` means
/// that an entry with that ID exists. An error means "unknown": it is never
/// read as "no entry".
pub(super) trait Accounts {
    /// Whether a passwd entry (an account) has the UID `uid`.
    fn has_account(&self, uid: u32) -> Result<bool, String>;
    /// Whether a group entry has the GID `gid`.
    fn has_group(&self, gid: u32) -> Result<bool, String>;
}

/// The account databases as the name service switch of the C library answers
/// them, through `getpwuid_r` and `getgrgid_r`: the local files, the dynamic
/// users of the service manager and directory services such as LDAP, SSSD and
/// FreeIPA. Accounts cannot collide with a run identity because of a source
/// the local files do not show. One ID is looked up at a time; directory
/// services usually do not let their entries be listed.
pub(super) struct NssAccounts;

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

    /// The first identity to try: the one after the identity recorded as
    /// handed out last, or the lowest identity of the range when the record
    /// is missing, unreadable, malformed or outside the range. The record is
    /// never trusted: every candidate is checked before it is handed out.
    fn after_last_handed_out(&self) -> u32 {
        let recorded = fs::read_to_string(self.root.join(POSITION_FILE))
            .ok()
            .and_then(|record| record.trim().parse::<u32>().ok());
        match recorded {
            Some(last) if self.range.contains(&last) && last + 1 < self.range.end => last + 1,
            Some(last) if self.range.contains(&last) => self.range.start,
            _ => self.range.start,
        }
    }

    /// True when `uid` may be handed to a run: inside the configured range
    /// and not the launcher's own identity.
    pub(super) fn allows(&self, uid: u32) -> bool {
        self.range.contains(&uid) && uid != unsafe { libc::getuid() }
    }

    /// Reserves the next free pair in round-robin order (see
    /// [`Self::allocate_with`]). Fails closed when the range is exhausted, a
    /// reservation cannot be made, or the system state cannot be read; a
    /// registered pair is never reused.
    pub(super) fn allocate(&self) -> Result<Identity, String> {
        self.allocate_with(&uid_task_count, &NssAccounts)
    }

    /// [`Self::allocate`] with the system facts supplied by the caller.
    ///
    /// Pairs are handed out in round-robin order: the search starts after the
    /// identity recorded as handed out last and wraps around at the end of
    /// the range. A pair whose run ended is therefore not handed out again
    /// while the range holds one that no run used since the last wrap. The
    /// order is a preference only: a pair is taken when, and only when, it is
    /// not reserved here, runs no task, and neither its UID nor its GID is an
    /// entry of the host's account databases.
    pub(super) fn allocate_with(
        &self,
        live_tasks: TaskCount<'_>,
        accounts: &dyn Accounts,
    ) -> Result<Identity, String> {
        let first = self.after_last_handed_out();
        let order = (first..self.range.end).chain(self.range.start..first);
        for uid in order {
            // An answer the account databases cannot give ends the search
            // here: the pair is neither handed out nor skipped as if it were
            // free.
            if require_free_of_host_entries(uid, accounts)? {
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
                    // The reservation is complete; only the record of the
                    // order is still missing. Without it the next allocation
                    // could start before this pair and hand it out again as
                    // soon as it is released, so this pair is given back.
                    if let Err(e) = fs::write(self.root.join(POSITION_FILE), format!("{uid}\n")) {
                        let given_back = self.remove_reservation(uid).is_ok();
                        return Err(format!(
                            "cannot record the position of run identity {uid}: {e}{}",
                            if given_back {
                                ""
                            } else {
                                "; the identity stays reserved"
                            }
                        ));
                    }
                    return Ok(Identity { uid, gid: uid });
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
        self.require_allowed(identity.uid)?;
        require_no_live_tasks(identity.uid, live_tasks)?;
        self.remove_reservation(identity.uid)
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
            // Only the entry named after the identity is its reservation; a
            // name such as `0200000` parses as 200000 but belongs to nobody.
            let Some(text) = name.to_str() else {
                continue;
            };
            let Some(uid) = text
                .parse::<u32>()
                .ok()
                .filter(|uid| uid.to_string() == text)
            else {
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
    /// file, both owned by the launcher and closed to other users.
    pub(super) fn is_proven(&self, uid: u32) -> Result<bool, String> {
        let owner = unsafe { libc::getuid() };
        let entry = self.entry(uid);
        let meta = fs::symlink_metadata(&entry)
            .map_err(|e| format!("cannot inspect identity reservation {uid}: {e}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() || meta.uid() != owner {
            return Ok(false);
        }
        // Other users must not be able to replace the marker inside the entry.
        if meta.permissions().mode() & 0o022 != 0 {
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
        self.drop_reservation_with(uid, &uid_task_count)
    }

    /// [`Self::drop_reservation`] with the task count supplied by the caller.
    pub(super) fn drop_reservation_with(
        &self,
        uid: u32,
        live_tasks: TaskCount<'_>,
    ) -> Result<(), String> {
        // The range is a fixed rule: it is checked before anything is read
        // from the system, so a forbidden identity is refused for that reason.
        self.require_allowed(uid)?;
        require_no_live_tasks(uid, live_tasks)?;
        self.remove_reservation(uid)
    }

    /// Refuses an identity the registry may never hand out.
    fn require_allowed(&self, uid: u32) -> Result<(), String> {
        if self.allows(uid) {
            return Ok(());
        }
        Err(format!(
            "identity {uid} is outside the run identity range; its entry is left untouched"
        ))
    }

    /// Removes the reservation of `uid`. Nothing is removed for an entry this
    /// launcher did not write; an entry that is already gone is fine.
    fn remove_reservation(&self, uid: u32) -> Result<(), String> {
        let entry = self.entry(uid);
        match fs::symlink_metadata(&entry) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("cannot inspect identity reservation {uid}: {e}")),
            Ok(_) => {}
        }
        if !self.is_proven(uid)? {
            return Err(format!(
                "entry {uid} was not written by this launcher; it is left untouched"
            ));
        }
        // The reservation is a directory holding only the marker. Anything
        // else in it was not put there by the launcher and stays.
        let mut foreign = None;
        for child in fs::read_dir(&entry)
            .map_err(|e| format!("cannot read identity reservation {uid}: {e}"))?
        {
            let child =
                child.map_err(|e| format!("cannot read identity reservation {uid}: {e}"))?;
            let name = child.file_name();
            if name != MARKER_FILE {
                foreign = Some(name.to_string_lossy().into_owned());
                break;
            }
        }
        if let Some(name) = foreign {
            return Err(format!(
                "identity reservation {uid} still holds {name}; it is left untouched"
            ));
        }
        match fs::remove_file(entry.join(MARKER_FILE)) {
            Ok(()) => {}
            // Removed between the listing above and now: nothing of ours is left.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "identity reservation {uid} lost its marker; it is left untouched"
                ))
            }
            Err(e) => return Err(format!("cannot remove marker of identity {uid}: {e}")),
        }
        match fs::remove_dir(&entry) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Put the marker back so the entry stays reclaimable.
                let _ = fs::write(entry.join(MARKER_FILE), marker_content(uid));
                Err(format!("cannot release identity {uid}: {e}"))
            }
        }
    }
}

/// True when the UID is a passwd entry or the GID is a group entry of the
/// host. Both namespaces are checked apart, because a run owns a pair: a
/// host account that holds only the GID could otherwise read and write the
/// files of the run. An unknown answer is an error.
fn require_free_of_host_entries(uid: u32, accounts: &dyn Accounts) -> Result<bool, String> {
    let account = accounts
        .has_account(uid)
        .map_err(|e| format!("cannot tell whether identity {uid} is free of host accounts: {e}"))?;
    let group = accounts
        .has_group(uid)
        .map_err(|e| format!("cannot tell whether identity {uid} is free of host groups: {e}"))?;
    Ok(account || group)
}

/// A pair is released only on a confirmed count of zero; an unknown count is
/// never read as "no tasks".
fn require_no_live_tasks(uid: u32, live_tasks: TaskCount<'_>) -> Result<(), String> {
    match live_tasks(uid) {
        Ok(0) => Ok(()),
        Ok(n) => Err(format!(
            "identity {uid} still has {n} live task(s); it stays reserved"
        )),
        Err(e) => Err(format!(
            "identity {uid} cannot be released: task count unknown ({e})"
        )),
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

/// Lists the UIDs named in the local passwd file. It is a filter for the
/// reclamation of reservations the launcher performs, not the check that
/// keeps a run identity from a host account: [`NssAccounts`] is. Directory
/// services do not show here. An unreadable file is an error.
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

/// Size of the buffer that receives the answer of a lookup, in bytes. The
/// C library's recommendation; grown on request of the library.
const NSS_BUFFER: usize = 1024;
/// Largest buffer a lookup uses, in bytes. An answer that needs more is
/// treated as unknown.
const NSS_MAX_BUFFER: usize = 1 << 20;

/// What one lookup of an ID in an account database returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// An entry with this ID exists.
    Taken,
    /// The database answered and holds no entry with this ID.
    Free,
    /// The buffer was too small for the entry; the lookup is repeated with
    /// a larger one.
    Retry,
    /// The answer cannot be trusted in either direction.
    Unknown,
}

/// Reads the result of a reentrant lookup. Only a report of success without
/// an entry (`getpwuid_r` and `getgrgid_r` of glibc) or of `ENOENT` (musl)
/// confirms that no entry exists. Every other code is an error of the lookup,
/// including the codes with which older name services reported "not found":
/// an entry that might exist is never handed out as if it did not.
fn nss_answer(code: libc::c_int, found: bool) -> Answer {
    if code == libc::ERANGE {
        return Answer::Retry;
    }
    match code {
        0 if found => Answer::Taken,
        0 => Answer::Free,
        libc::ENOENT if !found => Answer::Free,
        _ => Answer::Unknown,
    }
}

/// The reentrant lookup of a passwd entry by UID.
fn lookup_passwd(
    uid: u32,
    buffer: &mut [u8],
    entry: &mut libc::passwd,
    found: &mut *mut libc::passwd,
) -> libc::c_int {
    unsafe { libc::getpwuid_r(uid, entry, buffer.as_mut_ptr().cast(), buffer.len(), found) }
}

/// The reentrant lookup of a group entry by GID.
fn lookup_group(
    gid: u32,
    buffer: &mut [u8],
    entry: &mut libc::group,
    found: &mut *mut libc::group,
) -> libc::c_int {
    unsafe { libc::getgrgid_r(gid, entry, buffer.as_mut_ptr().cast(), buffer.len(), found) }
}

/// [`nss_entry_with_buffer`] with the buffer sizes of the launcher.
fn nss_entry<E>(
    id: u32,
    database: &'static str,
    kind: &'static str,
    lookup: impl Fn(u32, &mut [u8], &mut E, &mut *mut E) -> libc::c_int,
) -> Result<bool, String> {
    nss_entry_with_buffer(id, database, kind, NSS_BUFFER, NSS_MAX_BUFFER, lookup)
}

/// Looks one ID up in an account database through the name service switch.
/// `lookup` performs the reentrant library call; the buffer grows, starting
/// at `first` and up to `max` bytes, while the library reports that the
/// entry did not fit. `Ok(true)`: an entry exists. `Ok(false)`: the database
/// confirmed that none does. `Err`: the answer is unknown.
fn nss_entry_with_buffer<E>(
    id: u32,
    database: &'static str,
    kind: &'static str,
    first: usize,
    max: usize,
    lookup: impl Fn(u32, &mut [u8], &mut E, &mut *mut E) -> libc::c_int,
) -> Result<bool, String> {
    let mut capacity = first;
    loop {
        let mut buffer = vec![0u8; capacity];
        // The entry records of the C library consist of pointers and
        // integers only; the library fills the fields it finds.
        let mut entry: E = unsafe { std::mem::zeroed() };
        let mut found: *mut E = std::ptr::null_mut();
        let code = lookup(id, &mut buffer, &mut entry, &mut found);
        let reason = match nss_answer(code, !found.is_null()) {
            Answer::Taken => return Ok(true),
            Answer::Free => return Ok(false),
            Answer::Retry => {
                if capacity >= max {
                    "the answer does not fit the largest buffer".to_string()
                } else {
                    capacity = (capacity.max(1) * 2).min(max);
                    continue;
                }
            }
            Answer::Unknown if matches!(code, 0 | libc::ENOENT) => {
                "the database gave an inconsistent answer".to_string()
            }
            Answer::Unknown => std::io::Error::from_raw_os_error(code).to_string(),
        };
        return Err(format!(
            "cannot look up {kind} {id} in the {database} database: {reason}"
        ));
    }
}

impl Accounts for NssAccounts {
    fn has_account(&self, uid: u32) -> Result<bool, String> {
        nss_entry(uid, "passwd", "UID", lookup_passwd)
    }

    fn has_group(&self, gid: u32) -> Result<bool, String> {
        nss_entry(gid, "group", "GID", lookup_group)
    }
}

/// Every process whose real UID is `uid`. A process that disappears while it
/// is being inspected is skipped; any other failure to read the process table
/// is an error, because "no tasks found" must never mean "could not look".
pub(super) fn scan_uid_tasks(uid: u32) -> Result<Vec<i32>, String> {
    scan_tasks_in(Path::new("/proc"), uid)
}

/// [`scan_uid_tasks`] over a process table at `proc_root`, so the failure
/// paths can be exercised without breaking the real `/proc`.
fn scan_tasks_in(proc_root: &Path, uid: u32) -> Result<Vec<i32>, String> {
    let entries =
        fs::read_dir(proc_root).map_err(|e| format!("cannot list {}: {e}", proc_root.display()))?;
    let mut tasks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", proc_root.display()))?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let status = match fs::read_to_string(entry.path().join("status")) {
            Ok(status) => status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "cannot read {}/{pid}/status: {e}",
                    proc_root.display()
                ))
            }
        };
        let real_uid = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|uid| uid.parse::<u32>().ok())
            .ok_or_else(|| format!("{}/{pid}/status has no real UID", proc_root.display()))?;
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
        // `O_NOFOLLOW` refuses a symbolic link in place of the lock file; the
        // open descriptor is then checked for what it really is.
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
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

    /// Reserves an identity without consulting the host's process table or
    /// account databases, so logic tests do not depend on what the host
    /// runs. Tests of the host checks call `allocate()` or `allocate_with`
    /// directly.
    fn reserve(registry: &IdentityRegistry) -> Result<Identity, String> {
        registry.allocate_with(&|_| Ok(0), &no_accounts())
    }

    fn no_tasks(_: u32) -> Result<u64, String> {
        Ok(0)
    }

    fn no_accounts() -> impl Accounts {
        AccountsFrom(|_: u32| Ok(false), |_: u32| Ok(false))
    }

    fn reserved(registry: &IdentityRegistry) -> Vec<u32> {
        registry
            .reservations()
            .expect("list reservations")
            .into_iter()
            .map(|r| r.uid)
            .collect()
    }

    /// A second registry over the same root, as a second orchestrator
    /// process would open it.
    fn second_registry(root: &Path, range: Range<u32>) -> IdentityRegistry {
        IdentityRegistry::new(root, range, unsafe { (libc::getuid(), libc::getgid()) })
            .expect("second registry")
    }

    fn released(registry: &IdentityRegistry, identity: Identity) {
        registry
            .release_with(identity, &no_tasks)
            .expect("confirmed clean: released");
    }

    /// Allocation order: a fresh registry starts at its lowest identity and
    /// every later allocation, by any registry over the root, continues after
    /// the identity handed out last.
    #[test]
    fn sequential_allocations_continue_after_the_identity_handed_out_last() {
        let (root, registry) = registry(200000..200003);
        let first = reserve(&registry).expect("first");
        let second = second_registry(&root, 200000..200003)
            .allocate_with(&no_tasks, &no_accounts())
            .expect("second");
        let third = reserve(&registry).expect("third");
        assert_eq!([first.uid, second.uid, third.uid], [200000, 200001, 200002]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A pair whose run ended and was confirmed clean is not handed out again
    /// while the range still has a pair that no run used since the registry
    /// last wrapped around.
    #[test]
    fn a_released_pair_is_not_handed_out_again_while_unused_pairs_remain() {
        let (root, registry) = registry(200000..200003);
        let mut handed_out = Vec::new();
        for expected in [200000, 200001, 200002] {
            let identity = reserve(&registry).expect("identity");
            assert_eq!(identity.uid, expected, "the order moved backwards");
            assert!(
                !handed_out.contains(&identity.uid),
                "identity {} was handed out twice in a row of finished runs",
                identity.uid
            );
            handed_out.push(identity.uid);
            released(&registry, identity);
        }
        // Every pair has been used since the start: the order wraps.
        let wrapped = reserve(&registry).expect("identity after wrap");
        assert_eq!(wrapped.uid, 200000);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn allocation_wraps_when_only_an_earlier_pair_is_free() {
        let (root, registry) = registry(200000..200003);
        let first = reserve(&registry).expect("first");
        let second = reserve(&registry).expect("second");
        let third = reserve(&registry).expect("third");
        // The last pair of the range is in use: nothing follows it.
        let earlier = second.uid;
        released(&registry, second);
        let reused = reserve(&registry).expect("only the earlier pair is free");
        assert_eq!(reused.uid, earlier);
        assert_eq!(reserved(&registry), vec![first.uid, earlier, third.uid]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The record of the last identity is a hint for the order only. It is
    /// never trusted: unreadable, malformed or out-of-range content falls
    /// back to the lowest identity, and no pair is handed out that is not free.
    #[test]
    fn the_record_of_the_last_identity_is_only_a_hint() {
        let (root, registry) = registry(200000..200003);
        let record = root.join(POSITION_FILE);
        for content in ["not a number", "", "999", "200003", "-1", "4294967296"] {
            fs::write(&record, content).unwrap();
            let identity = reserve(&registry).expect("identity");
            assert_eq!(identity.uid, 200000, "content {content:?}");
            released(&registry, identity);
        }
        // A record outside the range is ignored: the order starts at the
        // lowest identity and still skips the pair that is in use.
        let held = reserve(&registry).expect("held");
        fs::write(&record, format!("{}\n", held.uid - 1)).unwrap();
        let next = reserve(&registry).expect("next");
        assert_eq!(next.uid, held.uid + 1);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The order never decides on its own: a pair that is reserved, holds a
    /// live task, belongs to a host account or carries a foreign entry is
    /// skipped wherever it lies, and nothing is reserved when none is free.
    #[test]
    fn the_allocation_order_never_overrides_the_safety_checks() {
        let (root, registry) = registry(200000..200005);
        let held = reserve(&registry).expect("held");
        assert_eq!(held.uid, 200000);
        // A foreign entry without the marker, where the order would continue.
        fs::create_dir(root.join("200001")).unwrap();
        let directory = Directory {
            users: vec![200002],
            groups: Vec::new(),
        };
        let not_free = || registry.allocate_with(&|uid| Ok(u64::from(uid == 200003)), &directory);
        // 200000 is reserved, 200001 is a foreign entry, 200002 is a host
        // account and 200003 runs a task that is not registered here.
        let identity = not_free().expect("one pair is free");
        assert_eq!(
            identity.uid, 200004,
            "the order handed out a pair that was not free"
        );
        let blocked = not_free().expect_err("no pair is free");
        assert!(blocked.contains("exhausted"), "{blocked}");
        // The foreign entry stays where it is, unproven.
        let proven: Vec<u32> = registry
            .reservations()
            .unwrap()
            .into_iter()
            .filter(|r| r.proven)
            .map(|r| r.uid)
            .collect();
        assert_eq!(proven, vec![held.uid, identity.uid]);
        assert!(root.join("200001").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }

    /// More sequential runs than the range holds pairs succeed, because a
    /// pair whose run was confirmed clean may be handed out again.
    #[test]
    fn sequential_runs_beyond_the_range_width_succeed_through_confirmed_release() {
        let (root, registry) = registry(200000..200002);
        let active = reserve(&registry).expect("active run");
        for _ in 0..12 {
            let identity = reserve(&registry).expect("identity for the next run");
            assert_ne!(identity.uid, active.uid, "an active pair was handed out");
            released(&registry, identity);
        }
        assert_eq!(reserved(&registry), vec![active.uid]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Two registries over one root interleave their allocations without
    /// ever handing the same pair to two active runs.
    #[test]
    fn active_runs_of_two_registries_never_share_a_pair() {
        let (root, first) = registry(200000..200003);
        let second = second_registry(&root, 200000..200003);
        let a = reserve(&first).expect("first, run one");
        let b = second
            .allocate_with(&no_tasks, &no_accounts())
            .expect("second, run one");
        let c = reserve(&first).expect("first, run two");
        let mut active = [a.uid, b.uid, c.uid];
        active.sort_unstable();
        assert_eq!(active, [200000, 200001, 200002]);
        let blocked = second
            .allocate_with(&no_tasks, &no_accounts())
            .expect_err("three active runs fill the range");
        assert!(blocked.contains("exhausted"), "{blocked}");
        released(&second, b);
        let d = reserve(&first).expect("first, run three");
        assert!(d.uid != a.uid && d.uid != c.uid);
        fs::remove_dir_all(&root).unwrap();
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
            let id = reserve(&registry).expect("identity");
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
        let first = reserve(&registry).expect("first");
        let second = reserve(&registry).expect("second");
        let blocked = reserve(&registry).expect_err("range is exhausted");
        assert!(blocked.contains("exhausted"), "{blocked}");
        assert_eq!(reserved(&registry).len(), 2);
        assert!(reserved(&registry).contains(&first.uid));
        assert!(reserved(&registry).contains(&second.uid));
        registry.release(first.clone()).expect("release");
        let reused = reserve(&registry).expect("released pair is reusable");
        assert_eq!(reused.uid, first.uid);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn release_refuses_while_tasks_of_the_identity_are_alive() {
        let (root, registry) = registry(200000..200001);
        let id = reserve(&registry).expect("identity");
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
        let id = reserve(&registry).expect("identity");
        let unknown = |_: u32| Err("cannot list /proc".to_string());
        let error = registry
            .release_with(id, &unknown)
            .expect_err("unknown task count must block release");
        assert!(error.contains("unknown"), "{error}");
        assert_eq!(reserved(&registry), vec![200000], "reservation must stay");

        let (other_root, other) = super::tests::registry(200001..200002);
        let error = other
            .allocate_with(&unknown, &no_accounts())
            .expect_err("unknown task count must block allocation");
        assert!(error.contains("cannot list /proc"), "{error}");
        assert!(reserved(&other).is_empty(), "nothing was reserved");
        let error = other
            .allocate_with(&no_tasks, &*Directory::empty().accounts_unreachable())
            .expect_err("unknown host accounts must block allocation");
        assert!(error.contains("host accounts"), "{error}");
        assert!(error.contains("directory server unreachable"), "{error}");
        assert!(reserved(&other).is_empty());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&other_root).unwrap();
    }

    /// A host account inside the range is never handed out.
    #[test]
    fn allocation_skips_host_accounts() {
        let (root, registry) = registry(200000..200003);
        let directory = Directory {
            users: vec![200000, 200002],
            groups: Vec::new(),
        };
        let id = registry
            .allocate_with(&no_tasks, &directory)
            .expect("identity");
        assert_eq!(id.uid, 200001);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_reservation_from_a_crashed_process_is_never_reused() {
        let (root, registry) = registry(200000..200001);
        // A stale reservation, as left by an orchestrator that died.
        fs::create_dir(root.join("200000")).unwrap();
        let blocked = reserve(&registry).expect_err("reserved identity");
        assert!(blocked.contains("exhausted"), "{blocked}");
        assert!(root.join("200000").exists(), "the reservation must stay");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_reservations_written_by_the_launcher_are_proven() {
        let (root, registry) = registry(200000..200003);
        let own = reserve(&registry).expect("identity");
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
        let identity = reserve(&registry).expect("identity");
        let entry = root.join(identity.uid.to_string());
        // Content the launcher never writes: the entry is not ours to remove.
        let stray = entry.join("stray");
        fs::write(&stray, b"x").unwrap();
        let error = registry
            .drop_reservation(identity.uid)
            .expect_err("a reservation with foreign content is kept");
        assert!(error.contains("stray"), "{error}");
        assert!(
            registry.is_proven(identity.uid).unwrap(),
            "a failed removal must not leave the entry without its marker"
        );
        fs::remove_file(&stray).unwrap();
        registry.drop_reservation(identity.uid).expect("drop");
        assert!(!entry.exists());
        registry
            .drop_reservation(identity.uid)
            .expect("an absent reservation is fine");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drop_reservation_fails_closed_while_the_task_count_is_unknown() {
        let (root, registry) = registry(200000..200001);
        let identity = reserve(&registry).expect("identity");
        let unknown = |_: u32| Err::<u64, _>("cannot list /proc".to_string());
        let error = registry
            .drop_reservation_with(identity.uid, &unknown)
            .expect_err("an unknown task count must block the removal");
        assert!(error.contains("unknown"), "{error}");
        let error = registry
            .drop_reservation_with(identity.uid, &|_| Ok(2))
            .expect_err("live tasks must block the removal");
        assert!(error.contains("2 live task"), "{error}");
        assert!(
            registry.is_proven(identity.uid).unwrap(),
            "the reservation must stay"
        );
        registry
            .drop_reservation_with(identity.uid, &no_tasks)
            .expect("no tasks: removed");
        assert!(registry.reservations().unwrap().is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drop_reservation_refuses_identities_outside_the_configured_range() {
        let caller = unsafe { (libc::getuid(), libc::getgid()) };
        let (root, wide) = registry(200000..200003);
        let identity = reserve(&wide).expect("identity");
        // A registry configured with a narrower range does not own that pair,
        // even though the entry carries the launcher's marker.
        let narrow = IdentityRegistry::new(&root, 200001..200003, caller).expect("registry");
        assert!(narrow.reservations().unwrap().is_empty());
        for uid in [identity.uid, 0, 1, 999, caller.0, u32::MAX] {
            let error = narrow
                .drop_reservation(uid)
                .expect_err("identity outside the range");
            assert!(
                error.contains("outside the run identity range"),
                "{uid}: {error}"
            );
        }
        assert!(root.join(identity.uid.to_string()).is_dir());
        // Only a registry whose range contains the pair releases it.
        wide.release(identity)
            .expect("the owning registry releases");
        assert!(wide.reservations().unwrap().is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drop_reservation_refuses_entries_the_launcher_did_not_write() {
        let (root, registry) = registry(200000..200001);
        let entry = root.join("200000");
        // No marker at all.
        fs::create_dir(&entry).unwrap();
        let error = registry
            .drop_reservation(200000)
            .expect_err("entry without marker");
        assert!(error.contains("not written by this launcher"), "{error}");
        // A marker that names another identity.
        fs::write(entry.join(MARKER_FILE), marker_content(200001)).unwrap();
        let error = registry
            .drop_reservation(200000)
            .expect_err("marker of another identity");
        assert!(error.contains("not written by this launcher"), "{error}");
        // A marker that is a symbolic link to a valid one.
        let outside = temp_dir("identity-marker");
        let valid = outside.join("valid");
        fs::write(&valid, marker_content(200000)).unwrap();
        fs::remove_file(entry.join(MARKER_FILE)).unwrap();
        std::os::unix::fs::symlink(&valid, entry.join(MARKER_FILE)).unwrap();
        let error = registry
            .drop_reservation(200000)
            .expect_err("symbolic link as marker");
        assert!(error.contains("not written by this launcher"), "{error}");
        assert!(valid.exists(), "the link target was not touched");
        // The launcher's own marker makes it ours again.
        fs::remove_file(entry.join(MARKER_FILE)).unwrap();
        fs::write(entry.join(MARKER_FILE), marker_content(200000)).unwrap();
        registry.drop_reservation(200000).expect("own entry");
        assert!(!entry.exists());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn a_reservation_writable_by_others_is_not_proven() {
        let (root, registry) = registry(200000..200001);
        let identity = reserve(&registry).expect("identity");
        // Another user could then replace the marker inside the entry.
        fs::set_permissions(root.join("200000"), fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!registry.is_proven(identity.uid).unwrap());
        assert_eq!(
            registry.reservations().unwrap(),
            vec![Reservation {
                uid: identity.uid,
                proven: false
            }]
        );
        let error = registry
            .drop_reservation(identity.uid)
            .expect_err("writable entry");
        assert!(error.contains("not written by this launcher"), "{error}");
        fs::set_permissions(root.join("200000"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(registry.is_proven(identity.uid).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reservations_ignore_names_that_are_not_canonical_identity_numbers() {
        let (root, registry) = registry(200000..200002);
        let identity = reserve(&registry).expect("identity");
        // Each of these parses as `identity.uid`, but none names its entry.
        for name in ["0200000", "+200000", "200000 "] {
            let foreign = root.join(name);
            fs::create_dir(&foreign).unwrap();
            fs::write(foreign.join(MARKER_FILE), marker_content(identity.uid)).unwrap();
        }
        assert_eq!(
            reserved(&registry),
            vec![identity.uid],
            "only the entry named after the identity is a reservation"
        );
        // The foreign entries are left alone.
        assert!(root.join("0200000").join(MARKER_FILE).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A stand-in for `/proc`: one directory per process, each holding the
    /// process status or nothing (the process left while being inspected).
    fn fake_proc(label: &str, processes: &[(i32, &str)]) -> PathBuf {
        let root = temp_dir(label);
        for (pid, status) in processes {
            let dir = root.join(pid.to_string());
            fs::create_dir(&dir).unwrap();
            if !status.is_empty() {
                fs::write(dir.join("status"), status).unwrap();
            }
        }
        root
    }

    fn status_of(uid: u32) -> String {
        format!("Name:\tprobe\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\t0\t0\t0\n")
    }

    #[test]
    fn scan_reports_every_task_of_the_identity_and_nothing_else() {
        let proc = fake_proc(
            "proc-complete",
            &[
                (1, &status_of(0)),
                (2, &status_of(200000)),
                (3, &status_of(200001)),
                (4, &status_of(200000)),
            ],
        );
        // `/proc` also holds entries that are not processes.
        fs::create_dir(proc.join("self")).unwrap();
        fs::write(proc.join("cpuinfo"), "processors\n").unwrap();
        let mut tasks = scan_tasks_in(&proc, 200000).expect("scan");
        tasks.sort_unstable();
        assert_eq!(tasks, vec![2, 4]);
        assert!(scan_tasks_in(&proc, 200002).unwrap().is_empty());
        fs::remove_dir_all(&proc).unwrap();
    }

    /// An unreadable process table is an error, never an empty task list.
    #[test]
    fn scan_fails_closed_when_the_process_table_cannot_be_read() {
        let missing = temp_dir("proc-missing");
        // `temp_dir` creates the directory; the scan needs it gone.
        fs::remove_dir(&missing).unwrap();
        let error = scan_tasks_in(&missing, 200000).expect_err("missing /proc");
        assert!(error.contains("cannot list"), "{error}");

        // A status that cannot be read (here: a directory in its place).
        let first = fake_proc("proc-status-unreadable", &[(7, "")]);
        fs::create_dir(first.join("7").join("status")).unwrap();
        let error = scan_tasks_in(&first, 200000).expect_err("unreadable status");
        assert!(error.contains("cannot read"), "{error}");
        assert!(error.contains("/7/status"), "{error}");

        // A status that carries no real UID.
        let second = fake_proc("proc-status-malformed", &[(8, "Name:\tbroken\n")]);
        let error = scan_tasks_in(&second, 200000).expect_err("malformed status");
        assert!(error.contains("no real UID"), "{error}");

        // One unreadable process makes the whole answer unknown.
        let third = fake_proc(
            "proc-partial",
            &[(9, &status_of(200000)), (10, "Name:\tbroken\n")],
        );
        let error = scan_tasks_in(&third, 200000).expect_err("partial scan");
        assert!(error.contains("/10/status"), "{error}");

        // A process that left while being inspected is skipped, not an error.
        let proc = fake_proc(
            "proc-vanished",
            &[(11, ""), (12, &status_of(200000)), (13, &status_of(7))],
        );
        assert_eq!(scan_tasks_in(&proc, 200000).unwrap(), vec![12]);
        for proc in [first, second, third, proc] {
            fs::remove_dir_all(&proc).unwrap();
        }
    }

    #[test]
    fn the_scan_of_the_real_process_table_finds_the_callers_own_tasks() {
        let me = unsafe { libc::getuid() };
        // The test process itself runs under the caller's identity, so a
        // correct scan of `/proc` can never report it as having no tasks.
        let tasks = scan_uid_tasks(me).expect("scan /proc");
        assert!(
            tasks.contains(&(std::process::id() as i32)),
            "the test process was not found under UID {me}"
        );
        assert!(uid_task_count(me).unwrap() >= 1);
    }

    /// A reservation is complete only together with the record of the order.
    /// When that record cannot be written, the just-reserved pair is given
    /// back instead of being handed out without a recorded position.
    #[test]
    fn a_reservation_is_given_back_when_its_position_cannot_be_recorded() {
        let (root, registry) = registry(200000..200002);
        // A directory in place of the record: it cannot be written.
        fs::create_dir(root.join(POSITION_FILE)).unwrap();
        let error = reserve(&registry).expect_err("the position cannot be recorded");
        assert!(error.contains("cannot record the position"), "{error}");
        assert!(registry.reservations().unwrap().is_empty(), "{error}");
        assert!(!root.join("200000").exists(), "the pair stayed reserved");
        fs::remove_dir(root.join(POSITION_FILE)).unwrap();
        let identity = reserve(&registry).expect("identity once the record can be written");
        assert_eq!(identity.uid, 200000);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Reclaiming the reservation a crashed run left behind does not move
    /// the record of the order: the next allocation continues after the pair
    /// handed out last, across registry instances, and the reclaimed pair
    /// returns only after the order has wrapped.
    #[test]
    fn reclaiming_a_stale_reservation_leaves_the_record_of_the_order_in_place() {
        let (root, registry) = registry(200000..200003);
        // The crashed run reserved the lowest pair; its registry knew no
        // other pair.
        let crashed = second_registry(&root, 200000..200001);
        let stale = crashed
            .allocate_with(&no_tasks, &no_accounts())
            .expect("stale reservation");
        assert_eq!(stale.uid, 200000);
        // A later registry instance continues after it.
        let active = reserve(&registry).expect("identity");
        assert_eq!(active.uid, 200001);
        // The crashed run is reclaimed: no task of its identity is left.
        crashed
            .drop_reservation_with(stale.uid, &no_tasks)
            .expect("stale reservation is reclaimed");
        let next = reserve(&registry).expect("identity after the reclaim");
        assert_eq!(
            next.uid, 200002,
            "the reclaimed pair was handed out before the order wrapped"
        );
        let wrapped = reserve(&registry).expect("identity after wrap");
        assert_eq!(wrapped.uid, 200000);
        let proven: Vec<u32> = registry
            .reservations()
            .unwrap()
            .into_iter()
            .filter(|r| r.proven)
            .map(|r| r.uid)
            .collect();
        assert_eq!(proven, vec![200000, 200001, 200002]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// When the record of the order cannot be written, the allocation fails
    /// closed after a stale reclaim as well: the pair is given back, nothing
    /// stays reserved, and allocation resumes safely once the record can be
    /// written again.
    #[test]
    fn a_failed_record_after_a_stale_reclaim_gives_the_pair_back() {
        let (root, registry) = registry(200000..200003);
        let stale = reserve(&registry).expect("stale reservation");
        assert_eq!(stale.uid, 200000);
        registry
            .drop_reservation_with(stale.uid, &no_tasks)
            .expect("stale reservation is reclaimed");
        // A directory in place of the record: it cannot be written.
        let record = root.join(POSITION_FILE);
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        let error = reserve(&registry).expect_err("the position cannot be recorded");
        assert!(error.contains("cannot record the position"), "{error}");
        assert!(registry.reservations().unwrap().is_empty(), "{error}");
        assert!(!root.join("200001").exists(), "the pair stayed reserved");
        fs::remove_dir(&record).unwrap();
        // The record was lost with the failure: the order starts at the
        // lowest identity and still hands out only free pairs.
        let identity = reserve(&registry).expect("identity once the record can be written");
        assert_eq!(identity.uid, 200000);
        assert_eq!(reserved(&registry), vec![200000]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_identity_with_live_tasks_is_never_allocated() {
        let (root, registry) = registry(200000..200002);
        let me = unsafe { libc::getuid() };
        // Every candidate is reported with the real count of a live identity.
        let error = registry
            .allocate_with(&|_| uid_task_count(me), &no_accounts())
            .expect_err("a live identity must not be allocated");
        assert!(error.contains("exhausted"), "{error}");
        assert!(registry.reservations().unwrap().is_empty());
        // Only the first candidate is live: the next free pair is taken.
        let (other_root, other) = super::tests::registry(200000..200003);
        let identity = other
            .allocate_with(&|uid| Ok(u64::from(uid == 200000)), &no_accounts())
            .expect("identity");
        assert_eq!(identity.uid, 200001);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&other_root).unwrap();
    }

    // Account-database checks. A stand-in for the name service switch lets
    // the registry be tested against accounts that exist only in a directory
    // service, without a host that runs LDAP, SSSD or FreeIPA.

    /// Account databases built from one answer function per namespace.
    struct AccountsFrom<A, G>(A, G);

    impl<A, G> Accounts for AccountsFrom<A, G>
    where
        A: Fn(u32) -> Result<bool, String>,
        G: Fn(u32) -> Result<bool, String>,
    {
        fn has_account(&self, uid: u32) -> Result<bool, String> {
            (self.0)(uid)
        }

        fn has_group(&self, gid: u32) -> Result<bool, String> {
            (self.1)(gid)
        }
    }

    /// A directory service as the account databases: the UIDs that hold a
    /// passwd entry and the GIDs that hold a group entry.
    struct Directory {
        users: Vec<u32>,
        groups: Vec<u32>,
    }

    impl Directory {
        /// A directory service that holds no entry.
        fn empty() -> Self {
            Self {
                users: Vec::new(),
                groups: Vec::new(),
            }
        }

        /// The same service, but it cannot answer account lookups.
        fn accounts_unreachable(&self) -> Box<dyn Accounts + '_> {
            Box::new(AccountsFrom(
                |_: u32| Err("directory server unreachable".to_string()),
                move |gid: u32| Ok(self.groups.contains(&gid)),
            ))
        }

        /// The same service, but it cannot answer group lookups.
        fn groups_unreachable(&self) -> Box<dyn Accounts + '_> {
            Box::new(AccountsFrom(
                move |uid: u32| Ok(self.users.contains(&uid)),
                |_: u32| Err("directory server unreachable".to_string()),
            ))
        }
    }

    impl Accounts for Directory {
        fn has_account(&self, uid: u32) -> Result<bool, String> {
            Ok(self.users.contains(&uid))
        }

        fn has_group(&self, gid: u32) -> Result<bool, String> {
            Ok(self.groups.contains(&gid))
        }
    }

    /// A pair is handed out only when its UID holds no passwd entry and its
    /// GID holds no group entry. The two namespaces are checked apart: an ID
    /// taken in one of them stays out of the runs, whether or not the other
    /// knows it.
    #[test]
    fn allocation_skips_ids_taken_in_the_passwd_or_in_the_group_namespace() {
        let (root, registry) = registry(200000..200004);
        // An account without a group of the same GID, and a group without an
        // account: entries a directory service holds that never reach the
        // local files.
        let directory = Directory {
            users: vec![200000],
            groups: vec![200002],
        };
        let first = registry
            .allocate_with(&no_tasks, &directory)
            .expect("identity");
        assert_eq!(
            first.uid, 200001,
            "an ID taken in one of the namespaces was handed out"
        );
        let second = registry
            .allocate_with(&no_tasks, &directory)
            .expect("identity");
        assert_eq!(second.uid, 200003);
        let blocked = registry
            .allocate_with(&no_tasks, &directory)
            .expect_err("the remaining IDs belong to the host");
        assert!(blocked.contains("exhausted"), "{blocked}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// An ID that a passwd and a group entry both claim is taken as well.
    #[test]
    fn allocation_skips_ids_taken_in_both_namespaces() {
        let (root, registry) = registry(200000..200002);
        let directory = Directory {
            users: vec![200000],
            groups: vec![200000],
        };
        let identity = registry
            .allocate_with(&no_tasks, &directory)
            .expect("identity");
        assert_eq!(identity.uid, 200001);
        fs::remove_dir_all(&root).unwrap();
    }

    /// An answer the databases cannot give is never read as "no entry". When
    /// a lookup fails, nothing is handed out and nothing is reserved, the
    /// record of the order does not move, and allocation resumes at the same
    /// pair once the databases answer.
    #[test]
    fn a_failing_account_lookup_blocks_allocation_and_leaves_the_order_in_place() {
        for name in ["accounts", "groups"] {
            let (root, registry) = registry(200000..200002);
            let directory = Directory::empty();
            let failing = if name == "accounts" {
                directory.accounts_unreachable()
            } else {
                directory.groups_unreachable()
            };
            let error = registry
                .allocate_with(&no_tasks, &*failing)
                .expect_err("an unknown account state must block allocation");
            assert!(
                error.contains("directory server unreachable"),
                "{name}: {error}"
            );
            // The error names the lookup that failed.
            let failed = if name == "accounts" {
                "host accounts"
            } else {
                "host groups"
            };
            assert!(
                error.contains(failed),
                "{name}: the error does not name the failed check: {error}"
            );
            assert!(
                registry.reservations().unwrap().is_empty(),
                "{name}: a pair was reserved although the host accounts were unknown"
            );
            assert!(
                !root.join(POSITION_FILE).exists(),
                "{name}: the order moved past a pair that was never handed out"
            );
            drop(failing);
            let identity = registry
                .allocate_with(&no_tasks, &directory)
                .expect("identity once the directory answers");
            assert_eq!(
                identity.uid, 200000,
                "{name}: the failed attempt moved the order"
            );
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// One unknown answer refuses the pair it belongs to. The registry does
    /// not skip past that pair to one it can check.
    #[test]
    fn an_unknown_answer_for_one_id_is_not_skipped() {
        let (root, registry) = registry(200000..200003);
        let held = reserve(&registry).expect("identity");
        assert_eq!(held.uid, 200000);
        // The databases answer every lookup but the one for the next pair.
        let directory = AccountsFrom(
            |uid: u32| {
                if uid == 200001 {
                    Err("connection timed out".to_string())
                } else {
                    Ok(false)
                }
            },
            |_: u32| Ok(false),
        );
        let error = registry
            .allocate_with(&no_tasks, &directory)
            .expect_err("an unknown answer must not be read as free");
        assert!(error.contains("connection timed out"), "{error}");
        assert!(error.contains("200001"), "{error}");
        assert_eq!(reserved(&registry), vec![200000], "nothing was reserved");
        fs::remove_dir_all(&root).unwrap();
    }

    /// The real databases, reached through the name service switch of the C
    /// library, report every ID the local files list as taken: an entry that
    /// exists locally can never look free to the registry.
    #[test]
    fn the_real_databases_report_every_locally_listed_id_as_taken() {
        for uid in passwd_uids().expect("local accounts") {
            assert!(
                NssAccounts
                    .has_account(uid)
                    .expect("lookup of a listed UID"),
                "UID {uid} is listed locally but the lookup did not find it"
            );
        }
        let listed: Vec<u32> = fs::read_to_string("/etc/group")
            .expect("local group file")
            .lines()
            .filter_map(|line| line.split(':').nth(2)?.parse().ok())
            .collect();
        assert!(!listed.is_empty(), "the host lists no groups");
        for gid in listed {
            assert!(
                NssAccounts.has_group(gid).expect("lookup of a listed GID"),
                "GID {gid} is listed locally but the lookup did not find it"
            );
        }
    }

    /// An ID that neither real database knows is free. The entry of the root
    /// account is found through the smallest buffer too: the lookup grows
    /// the buffer until the answer fits.
    #[test]
    fn the_real_lookup_reports_an_unknown_id_as_free_and_grows_the_answer_buffer() {
        // No account holds this ID: it lies far above the ranges directory
        // services assign and is absent from the local files of the host.
        let unknown = 4294967290;
        assert!(!NssAccounts.has_account(unknown).expect("lookup of a UID"));
        assert!(!NssAccounts.has_group(unknown).expect("lookup of a GID"));

        let account = nss_entry_with_buffer(0, "passwd", "UID", 1, NSS_MAX_BUFFER, lookup_passwd)
            .expect("lookup of the root account through a one-byte buffer");
        assert!(account);
        let group = nss_entry_with_buffer(0, "group", "GID", 1, NSS_MAX_BUFFER, lookup_group)
            .expect("lookup of the root group through a one-byte buffer");
        assert!(group);
    }

    /// A lookup whose answer does not fit the largest buffer is an error. It
    /// is never read as "no entry".
    #[test]
    fn the_real_lookup_fails_closed_when_the_answer_fits_no_buffer() {
        let error = nss_entry_with_buffer(0, "passwd", "UID", 8, 8, lookup_passwd)
            .expect_err("the answer cannot fit");
        assert!(
            error.contains("cannot look up UID 0 in the passwd database"),
            "{error}"
        );
        assert!(error.contains("does not fit"), "{error}");
        let error = nss_entry_with_buffer(0, "group", "GID", 8, 8, lookup_group)
            .expect_err("the answer cannot fit");
        assert!(
            error.contains("cannot look up GID 0 in the group database"),
            "{error}"
        );
        assert!(error.contains("does not fit"), "{error}");
    }

    /// Only an answer that confirms the absence of an entry is read as
    /// free. Every other answer is either an entry, a buffer too small, or
    /// unknown.
    #[test]
    fn only_a_confirmed_absence_is_free() {
        use Answer::*;
        assert_eq!(nss_answer(0, false), Free);
        assert_eq!(nss_answer(libc::ENOENT, false), Free);
        assert_eq!(nss_answer(0, true), Taken);
        assert_eq!(nss_answer(libc::ENOENT, true), Unknown);
        assert_eq!(nss_answer(libc::ERANGE, false), Retry);
        assert_eq!(nss_answer(libc::ERANGE, true), Retry);
        for code in [
            libc::EIO,
            libc::ETIMEDOUT,
            libc::EAGAIN,
            libc::EBUSY,
            libc::ENOMEM,
            libc::EMFILE,
            libc::EINTR,
            libc::EACCES,
            libc::EPERM,
            libc::EBADF,
            libc::ESRCH,
        ] {
            assert_eq!(nss_answer(code, false), Unknown, "code {code}");
            assert_eq!(nss_answer(code, true), Unknown, "code {code}");
        }
    }

    // The tests below change the identity of a child process and therefore
    // need a root test runner. They fail (not skip) without root. Run them
    // with:
    //
    // ```text
    // sudo -E env PATH="$PATH" cargo test --locked --lib \
    //   sandbox::prototype::identity::tests -- --ignored --test-threads=1
    // ```

    fn require_root() {
        assert_eq!(
            unsafe { libc::geteuid() },
            0,
            "this test requires a root test runner"
        );
    }

    /// Starts a process under `uid` that no launcher owns, as a crashed
    /// orchestrator leaves it.
    fn leak_task_as(uid: u32) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sleep");
        child
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            child.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(uid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        child.spawn().expect("spawn the leaked process")
    }

    fn wait_until(deadline: Instant, condition: impl Fn() -> bool) -> bool {
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    /// A stale reservation of an identity that still runs tasks, as a crash
    /// leaves it: nothing is dropped while the tasks are alive, and the pair
    /// is reusable once they are gone.
    #[test]
    #[ignore = "requires root: sets the UID of a child process"]
    fn a_stale_reservation_is_dropped_only_after_its_tasks_are_gone() {
        require_root();
        let caller = unsafe { (libc::getuid(), libc::getgid()) };
        let (root, registry) = registry(200000..200003);
        let mut leaked = leak_task_as(200000);
        assert!(
            wait_until(Instant::now() + Duration::from_secs(5), || {
                scan_uid_tasks(200000).is_ok_and(|tasks| !tasks.is_empty())
            }),
            "the leaked process did not start"
        );
        // Allocation never hands out the identity the leaked process uses.
        let fresh = registry.allocate().expect("identity");
        assert_eq!(fresh.uid, 200001);

        // The crashed orchestrator reserved 200000 before its process leaked.
        let stale = IdentityRegistry::new(&root, 200000..200001, caller).expect("registry");
        let stale_identity = stale
            .allocate_with(&no_tasks, &NssAccounts)
            .expect("stale reservation");
        assert_eq!(stale_identity.uid, 200000);
        let error = stale
            .drop_reservation(200000)
            .expect_err("live tasks must block the removal");
        assert!(error.contains("live task"), "{error}");
        assert!(
            stale.is_proven(200000).unwrap(),
            "the reservation must stay"
        );

        let _ = leaked.kill();
        let _ = leaked.wait();
        assert!(wait_until(Instant::now() + Duration::from_secs(5), || {
            scan_uid_tasks(200000).is_ok_and(|tasks| tasks.is_empty())
        }));
        stale
            .drop_reservation(200000)
            .expect("no tasks left: the stale reservation is reclaimed");
        assert!(stale.reservations().unwrap().is_empty());
        // The reclaimed pair is not handed out again while the range holds
        // unused pairs, and it comes back once the order has wrapped. The
        // range 200000..200003 holds three pairs, so 200002 is the last one.
        let next = registry.allocate().expect("identity");
        assert_eq!(next.uid, 200002);
        let wrapped = registry.allocate().expect("identity after wrap");
        assert_eq!(
            wrapped.uid, 200000,
            "the range was exhausted before the wrap"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// An entry planted with a valid marker but owned by another user is not
    /// ours: it is neither listed as proven nor removed.
    #[test]
    #[ignore = "requires root: changes the owner of a registry entry"]
    fn an_entry_owned_by_another_user_is_never_reclaimed() {
        require_root();
        let (root, registry) = registry(200000..200001);
        let identity = reserve(&registry).expect("identity");
        let entry = root.join(identity.uid.to_string());
        let marker = entry.join(MARKER_FILE);
        let path = std::ffi::CString::new(entry.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(path.as_ptr(), 1, 1) }, 0);
        let marker_path = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(marker_path.as_ptr(), 1, 1) }, 0);
        assert!(!registry.is_proven(identity.uid).unwrap());
        assert_eq!(
            registry.reservations().unwrap(),
            vec![Reservation {
                uid: identity.uid,
                proven: false
            }]
        );
        let error = registry
            .drop_reservation(identity.uid)
            .expect_err("a foreign entry is kept");
        assert!(error.contains("not written by this launcher"), "{error}");
        assert!(marker.is_file(), "the foreign entry was modified");
        // Restore the owner so the shared test directory can be removed.
        assert_eq!(unsafe { libc::chown(path.as_ptr(), 0, 0) }, 0);
        assert_eq!(unsafe { libc::chown(marker_path.as_ptr(), 0, 0) }, 0);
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
    fn ci_lock_refuses_a_dangling_symbolic_link_without_creating_its_target() {
        let base = temp_dir("ci-lock-dangling");
        let target = base.join("target");
        std::os::unix::fs::symlink(&target, base.join("ci.lock")).unwrap();
        let error = CiLock::acquire(&base.join("ci.lock"), Duration::ZERO)
            .expect_err("dangling symlink refused");
        assert!(error.contains("cannot open CI lock"), "{error}");
        assert!(!target.exists(), "the lock created a file through the link");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ci_lock_refuses_everything_but_a_regular_file() {
        let base = temp_dir("ci-lock-regular");
        // A directory is refused by the open itself.
        let dir = base.join("ci.lock");
        fs::create_dir(&dir).unwrap();
        CiLock::acquire(&dir, Duration::ZERO).expect_err("directory refused");
        assert!(dir.is_dir(), "the directory was replaced");
        // A FIFO can be opened for reading and writing, so only the check on
        // the opened descriptor refuses it.
        let fifo = base.join("ci.fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let error = CiLock::acquire(&fifo, Duration::ZERO).expect_err("FIFO refused");
        assert!(error.contains("regular file"), "{error}");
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
