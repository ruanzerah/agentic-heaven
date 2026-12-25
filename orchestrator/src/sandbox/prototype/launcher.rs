//! Landlock + seccomp + unique-identity CI launcher prototype.
//!
//! Test-only prototype code; not compiled into production builds. Nothing in
//! MCP, the service, the CLI or `run_ci` can reach it.
//!
//! Lifecycle of [`launch`]: probe the host -> take the CI lock -> reclaim
//! identities left by crashed runs -> reserve a fresh UID/GID -> fork a child
//! that closes every inherited descriptor, drops to the run identity, applies
//! the rlimits, `no_new_privs`, the Landlock ruleset and the seccomp filter,
//! and only then executes the command -> the parent verifies the child's
//! identity and confinement before releasing it -> monitor with timeout,
//! memory/CPU watchdog and bounded logs -> kill the whole run -> clean the
//! scratch area as the run identity -> release the identity and the lock.
//!
//! The checkout never travels through the confined child: a sender process
//! reads the read-only checkout with the launcher's privileges, without
//! following symbolic links, and streams it through a pipe; the child
//! receives the stream after dropping to the run identity.
//!
//! The command starts in the root of its copy of the checkout and its Git
//! must accept a repository there. The launcher owns that directory, which
//! Git refuses under another user: [`provision_git_config`] names it, and
//! nothing else, in the global Git configuration of the run.
//!
//! [`launch_policy_only`] exists for isolated Landlock/seccomp policy
//! validation on hosts without privileges. It is not a sandbox.
//!
//! # Residual risks
//!
//! * **Git trusts the workspace.** The run's Git accepts a repository at the
//!   root of its working directory although the launcher owns that
//!   directory. The entry names one path of one run: a repository in the
//!   run's home or temporary directory, which the launcher owns as well,
//!   stays refused, and the configuration is removed with the run. This
//!   holds only while the runtime image ships no system Git configuration
//!   (`/etc/gitconfig`) that names other directories: the run may read it.
//! * **After `fork`.** The ruleset and the seccomp program are prepared before
//!   the fork; the child itself only calls libc functions, receives the
//!   checkout into the run directory (as the run identity, before any
//!   confinement) and reports errors. That copy allocates memory in a forked
//!   copy of a possibly multi-threaded process. It is bounded by
//!   `RLIMIT_FSIZE`, `RLIMIT_NOFILE` and a depth limit, and the gate
//!   handshake bounds the parent's wait.
//! * **Parent death.** The launcher process dies with the process that
//!   started it and the confined child dies with the launcher: its
//!   parent-death signal is armed again after the identity drop, because the
//!   kernel clears it on a credential change. Descendants that were already
//!   reparented when the launcher died keep running, confined, until the next
//!   launch reclaims their identity; if the orchestrator never returns they
//!   stay, so the service supervisor must restart it.
//! * **Disk.** Fixture directories have no byte or inode quota. An explicit
//!   static layout checks pre-mounted tmpfs limits at launch; the mount
//!   topology must remain stable for the run.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::ci;
use crate::sandbox::probe::{
    children_of_leader, landlock_abi, Privileges, SandboxCapabilities, CI_REQUIREMENTS,
    CLOSE_RANGE_FLAGS, POLICY_ONLY_REQUIREMENTS,
};

use super::identity::{
    has_host_entries, require_private_dir, scan_uid_tasks, Accounts, CiLock, Identity,
    IdentityRegistry, LocalAccounts, Reservation, DEFAULT_ID_RANGE,
};
use super::landlock_policy::{self, Scratch};
use super::process_tree::{kill_process_tree, process_tree_usage};
use super::scratch_mounts::{self, StaticScratch};
use super::seccomp::SyscallFilter;
use crate::util::random_hex;

/// Resource limits of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub memory_mb: u64,
    pub cpu_secs: u64,
    pub max_processes: u64,
    pub max_file_mb: u64,
    pub max_files: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mb: ci::DEFAULT_MEMORY_MB,
            cpu_secs: ci::DEFAULT_CPU_SECS,
            max_processes: ci::DEFAULT_MAX_PROCESSES,
            max_file_mb: ci::DEFAULT_MAX_FILE_MB,
            max_files: ci::DEFAULT_MAX_FILES,
        }
    }
}

/// Where the sandbox keeps its state.
#[derive(Debug, Clone)]
pub(super) struct SandboxConfig {
    /// Holds the static `workspace`, `ci-home` and `tmp` directories.
    pub scratch_root: PathBuf,
    static_scratch: Option<StaticScratch>,
    /// Directory of reserved run identities.
    pub registry_root: PathBuf,
    /// Lock file that permits one active run.
    pub lock_path: PathBuf,
    pub id_range: std::ops::Range<u32>,
    pub max_lock_wait: Duration,
}

impl SandboxConfig {
    /// Fixture layout rooted at `root`, with ordinary scratch directories.
    pub(super) fn under(root: &Path) -> Self {
        Self {
            scratch_root: root.join("scratch"),
            static_scratch: None,
            registry_root: root.join("identities"),
            lock_path: root.join("ci.lock"),
            id_range: DEFAULT_ID_RANGE,
            max_lock_wait: Duration::from_secs(30),
        }
    }

    /// Require three separately provisioned tmpfs mounts at the scratch parents.
    pub(super) fn with_static_scratch(mut self, layout: StaticScratch) -> Self {
        self.static_scratch = Some(layout);
        self
    }
}

/// One CI run.
#[derive(Debug, Clone)]
pub(super) struct LaunchRequest {
    pub config: SandboxConfig,
    pub limits: Limits,
    /// Trusted absolute path to a read-only checkout. The sender opens each
    /// component without following links, starting at the launcher's `/`.
    pub source: PathBuf,
    pub command: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub timeout: Duration,
}

/// The sandbox could not be established; the command was not executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SandboxError(pub String);

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SandboxError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for SandboxError {
    fn from(message: &str) -> Self {
        Self(message.to_string())
    }
}

/// Result of a run that was executed inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunOutcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub memory_exceeded: bool,
    pub cpu_exceeded: bool,
    /// Captured output, bounded to `ci::MAX_LOG_BYTES`.
    pub logs: String,
    pub duration_ms: i64,
    /// UID/GID of the run; `None` for policy-only validation.
    pub identity: Option<(u32, u32)>,
}

impl RunOutcome {
    /// True when the command exited successfully within every limit.
    pub(super) fn passed(&self) -> bool {
        self.exit_code == 0 && !self.timed_out && !self.memory_exceeded && !self.cpu_exceeded
    }
}

/// Serializes launches inside one process; the file lock covers other processes.
static ACTIVE_RUN: Mutex<()> = Mutex::new(());

/// Longest wait for a helper of the launcher.
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);

/// How the identity of the child is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Production prototype: drop to a fresh UID/GID and verify everything.
    UniqueIdentity,
    /// Isolated policy validation without a UID drop; not a sandbox.
    PolicyOnly,
}

/// Runs `command` inside the sandbox. Fails closed: a missing capability or a
/// failed control returns an error and never executes the command unconfined.
pub(super) fn launch(request: &LaunchRequest) -> Result<RunOutcome, SandboxError> {
    run(request, Mode::UniqueIdentity)
}

/// Isolated Landlock/seccomp policy validation on hosts without privileges.
///
/// The child keeps the caller's UID and groups, so identity isolation,
/// cross-run signals, exact process limits and identity-scoped cleanup are not
/// validated here. It refuses to run for a privileged caller.
#[cfg(test)]
pub(super) fn launch_policy_only(request: &LaunchRequest) -> Result<RunOutcome, SandboxError> {
    run(request, Mode::PolicyOnly)
}

fn fail<T>(message: impl Into<String>) -> Result<T, SandboxError> {
    Err(SandboxError(message.into()))
}

fn run(request: &LaunchRequest, mode: Mode) -> Result<RunOutcome, SandboxError> {
    run_with_probe(request, mode, SandboxCapabilities::probe)
}

fn run_with_probe(
    request: &LaunchRequest,
    mode: Mode,
    probe: impl FnOnce() -> SandboxCapabilities,
) -> Result<RunOutcome, SandboxError> {
    check_layout(request)?;
    let requirements = match mode {
        Mode::UniqueIdentity => CI_REQUIREMENTS,
        Mode::PolicyOnly => POLICY_ONLY_REQUIREMENTS,
    };
    let capabilities = probe();
    if let Err(reasons) = capabilities.require(requirements) {
        return fail(format!(
            "host cannot run the CI sandbox: {}",
            reasons.join("; ")
        ));
    }
    // Policy validation keeps the caller's identity, so it must refuse a
    // privileged caller before acquiring the run lock or starting the job.
    if mode == Mode::PolicyOnly {
        policy_only_caller(capabilities.privileges).map_err(|reasons| {
            SandboxError(format!("host cannot run policy validation: {reasons}"))
        })?;
    }
    let _active = ACTIVE_RUN
        .lock()
        .map_err(|_| SandboxError("CI launcher lock is poisoned".to_string()))?;
    let lock = CiLock::acquire(&request.config.lock_path, request.config.max_lock_wait)
        .map_err(SandboxError)?;
    let result = match mode {
        Mode::UniqueIdentity => run_with_identity(request),
        Mode::PolicyOnly => run_policy_only(request),
    };
    drop(lock);
    result
}

/// Policy validation must never run with privileges: the child would keep the
/// caller's identity and capabilities. Unknown privileges fail closed.
fn policy_only_caller(privileges: Option<Privileges>) -> Result<(), String> {
    let Some(privileges) = privileges else {
        return Err(
            "process privileges are unknown (/proc/self/status is unreadable or malformed)"
                .to_string(),
        );
    };
    let mut reasons = Vec::new();
    if privileges.euid == 0 {
        reasons.push("the caller is root".to_string());
    }
    if privileges.can_setuid || privileges.can_setgid || privileges.can_signal_other_users {
        reasons.push("the caller holds capabilities".to_string());
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons.join("; "))
    }
}

fn check_layout(request: &LaunchRequest) -> Result<(), SandboxError> {
    let config = &request.config;
    for path in [
        &config.scratch_root,
        &config.registry_root,
        &config.lock_path,
        &request.source,
    ] {
        if !path.is_absolute() {
            return fail(format!(
                "sandbox paths must be absolute: {}",
                path.display()
            ));
        }
    }
    // This is only a preflight diagnostic. The sender anchors and opens the
    // source independently; it does not rely on this path-based check.
    if !request.source.is_dir() {
        return fail(format!(
            "checkout does not exist: {}",
            request.source.display()
        ));
    }
    for (inner, outer) in [
        (&config.registry_root, &config.scratch_root),
        (&request.source, &config.scratch_root),
    ] {
        if inner.starts_with(outer) {
            return fail(format!(
                "{} must not be inside the scratch root {}",
                inner.display(),
                outer.display()
            ));
        }
    }
    Ok(())
}

fn run_with_identity(request: &LaunchRequest) -> Result<RunOutcome, SandboxError> {
    // The layout is checked before anything below it is created.
    validate_layout(request)?;
    let registry = IdentityRegistry::new(
        &request.config.registry_root,
        request.config.id_range.clone(),
        unsafe { (libc::getuid(), libc::getgid()) },
    )
    .map_err(SandboxError)?;
    let root = request.config.scratch_root.clone();
    prepare_parents(&root)?;
    let accounts = LocalAccounts::load().map_err(SandboxError)?;
    let problems = reclaim_orphans(&registry, &root, &accounts);
    require_only_reserved(&root, &registry)?;
    let identity = registry.allocate().map_err(SandboxError)?;
    let run = Scratch::under(&root, &identity.uid.to_string());
    // The directories belong to the run identity (group-writable, owned by
    // the launcher) before anything untrusted can run.
    // Directory creation can fail partway through. Leave the reservation for
    // checked stale reclamation rather than releasing it with scratch left over.
    create_run_dirs(&identity, &run)?;
    let mut outcome = run_in_launcher(LauncherJob {
        request,
        mode: Mode::UniqueIdentity,
        identity: Some(&identity),
        registry: Some(&registry),
        run: &run,
    });
    for problem in problems {
        if let Ok(outcome) = &mut outcome {
            outcome
                .logs
                .push_str(&format!("\nSANDBOX WARNING: {problem}"));
        }
    }
    // The launcher releases the pair only after successful cleanup. If it
    // refuses cleanup or dies, the reservation is left for stale reclamation.
    outcome
}

fn run_policy_only(request: &LaunchRequest) -> Result<RunOutcome, SandboxError> {
    validate_layout(request)?;
    let root = request.config.scratch_root.clone();
    prepare_parents(&root)?;
    // Policy validation has no registry, so it cannot attribute entries of the
    // parent directories; the run works in its own fresh directory and removes
    // only that one.
    let run = Scratch::under(&root, &format!("policy-{}", random_hex(8)));
    run_in_launcher(LauncherJob {
        request,
        mode: Mode::PolicyOnly,
        identity: None,
        registry: None,
        run: &run,
    })
}

fn close_fds(fds: &[RawFd]) {
    for fd in fds {
        unsafe {
            libc::close(*fd);
        }
    }
}

/// Closes every descriptor from 3 up except `keep`, then asks the kernel
/// which descriptors are still open and refuses any survivor. Used right
/// after a `fork`, before the copy does anything else: a launcher or helper
/// process would otherwise carry the caller's sockets, database handles and
/// pipes across a launcher or identity boundary.
fn close_inherited(keep: &[RawFd]) -> io::Result<()> {
    let mut kept: Vec<u32> = keep
        .iter()
        .map(|fd| u32::try_from(*fd))
        .collect::<Result<_, _>>()
        .map_err(|_| io::Error::other("descriptor out of range"))?;
    kept.sort_unstable();
    kept.dedup();
    // The gaps between the descriptors that stay open.
    let mut ranges = Vec::with_capacity(kept.len() + 1);
    let mut previous = 2u32;
    for fd in &kept {
        ranges.push((previous + 1, fd.saturating_sub(1)));
        previous = *fd;
    }
    ranges.push((previous + 1, u32::MAX));
    let mut closed_all = true;
    for (first, last) in ranges {
        if first > last {
            continue;
        }
        closed_all &= unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first as libc::c_uint,
                last as libc::c_uint,
                CLOSE_RANGE_FLAGS,
            ) == 0
        };
    }
    if !closed_all {
        // `close_range(2)` is unavailable (Linux before 5.11) or refused:
        // close what the kernel lists as open instead.
        for fd in open_descriptors()? {
            if fd >= 3 && !kept.contains(&fd) {
                unsafe {
                    libc::close(fd as RawFd);
                }
            }
        }
    }
    // Prove it, whichever way the closing was done: nothing outside the keep
    // set is still open.
    let survivors: Vec<u32> = open_descriptors()?
        .into_iter()
        .filter(|fd| *fd >= 3 && !kept.contains(fd))
        .collect();
    match survivors.as_slice() {
        [] => Ok(()),
        [fd, ..] => Err(io::Error::other(format!(
            "descriptor {fd} survived the close"
        ))),
    }
}

/// Every descriptor the kernel reports as open for this process. The
/// descriptor of the listing itself is not part of the answer.
fn open_descriptors() -> io::Result<Vec<u32>> {
    let listing = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if listing < 0 {
        return Err(errno());
    }
    let listing = unsafe { fs::File::from_raw_fd(listing) };
    let own = listing.as_raw_fd() as u32;
    let mut fds = Vec::new();
    for entry in fs::read_dir(format!("/proc/self/fd/{own}"))? {
        let name = entry?.file_name();
        let fd = name
            .to_str()
            .and_then(|fd| fd.parse::<u32>().ok())
            .ok_or_else(|| io::Error::other("unreadable descriptor list"))?;
        if fd != own {
            fds.push(fd);
        }
    }
    // Listing the directory opened a descriptor of its own; it is closed
    // again by now, and only descriptors that are still open are reported.
    fds.retain(|fd| unsafe { libc::fcntl(*fd as RawFd, libc::F_GETFD) } >= 0);
    Ok(fds)
}

/// What a launcher process runs.
struct LauncherJob<'a> {
    request: &'a LaunchRequest,
    mode: Mode,
    identity: Option<&'a Identity>,
    registry: Option<&'a IdentityRegistry>,
    run: &'a Scratch,
}

/// Extra time a launcher process may take beyond the run's own timeout.
const LAUNCHER_GRACE: Duration = Duration::from_secs(90);

/// Runs the job in a dedicated launcher process. That process is a child
/// subreaper: every descendant of the run, including double-forked ones,
/// becomes its child, so it can terminate and reap them without touching any
/// other process of the caller and without leaving zombies behind. It dies
/// with its parent, and its reply is read with a deadline.
fn run_in_launcher(job: LauncherJob<'_>) -> Result<RunOutcome, SandboxError> {
    let LauncherJob {
        request,
        mode,
        identity,
        registry,
        run,
    } = job;
    let (reply_read, reply_write) = make_pipe().map_err(|_| "cannot create reply pipe")?;
    let launcher = unsafe {
        match libc::fork() {
            -1 => {
                close_fds(&[reply_read, reply_write]);
                return fail(format!("cannot fork the launcher process: {}", errno()));
            }
            0 => launcher_process(request, mode, identity, registry, run, reply_write),
            pid => pid,
        }
    };
    close_fds(&[reply_write]);
    let deadline = Instant::now() + request.timeout + LAUNCHER_GRACE;
    let reply = read_until(reply_read, deadline);
    close_fds(&[reply_read]);
    match reply {
        Ok(reply) => match wait_bounded(launcher, HELPER_TIMEOUT) {
            Ok(_) => parse_reply(&reply),
            Err(error) => fail(format!("launcher process: {error}")),
        },
        Err(error) => {
            // A launcher that stops answering is killed together with its
            // confined child. In identity mode anything left is reclaimed by
            // the next launch; a policy validation leaves its descendants
            // confined, reparented to init, until they exit by themselves.
            unsafe {
                libc::kill(launcher, libc::SIGKILL);
            }
            let _ = wait_bounded(launcher, HELPER_TIMEOUT);
            fail(format!(
                "launcher process did not answer before the deadline: {error}"
            ))
        }
    }
}

/// The launcher process of one run.
fn launcher_process(
    request: &LaunchRequest,
    mode: Mode,
    identity: Option<&Identity>,
    registry: Option<&IdentityRegistry>,
    run: &Scratch,
    reply: RawFd,
) -> ! {
    let parent = unsafe { libc::getppid() };
    // Nothing of the caller crosses into this process: its sockets, database
    // handles and pipes are closed first, before anything else runs. The
    // helpers this process forks close what they inherit in turn.
    if close_inherited(&[reply]).is_err() {
        unsafe {
            libc::_exit(125);
        }
    }
    // The launcher dies with the process that started it; the confined child
    // in turn dies with the launcher.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
            || libc::getppid() != parent
        {
            libc::_exit(125);
        }
    }
    let outcome = launcher_run(request, mode, identity, registry, run);
    let text = encode_reply(
        &outcome,
        identity.map(|identity| (identity.uid, identity.gid)),
    );
    let _ = write_all(reply, text.as_bytes());
    unsafe {
        libc::close(reply);
    }
    unsafe {
        libc::_exit(i32::from(outcome.is_err()));
    }
}

fn launcher_run(
    request: &LaunchRequest,
    mode: Mode,
    identity: Option<&Identity>,
    registry: Option<&IdentityRegistry>,
    run: &Scratch,
) -> Result<RunOutcome, SandboxError> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return fail(format!("cannot become a child subreaper: {}", errno()));
    }
    if mode == Mode::PolicyOnly {
        for dir in run.dirs() {
            create_dir_exact(dir, 0o700)
                .map_err(|e| SandboxError(format!("cannot create {}: {e}", dir.display())))?;
        }
    }
    let outcome = execute(request, mode, identity, run);
    match (mode, identity, registry) {
        // Nothing the command started may outlive this launcher.
        (Mode::PolicyOnly, _, _) => terminate_descendants(Duration::from_secs(5))
            .and_then(|()| clean_run_contents(run))
            .and_then(|()| reap_children())
            .and_then(|()| remove_run_dirs(run))
            .map_err(|e| e.to_string()),
        // Every task of the identity is terminated; as this process is the
        // subreaper, the zombies of the run are its children and are reaped
        // here. The identity then removes its own files.
        (Mode::UniqueIdentity, Some(identity), Some(registry)) => {
            let accounts = LocalAccounts::load().map_err(SandboxError)?;
            with_identity_cleanup(registry, identity.uid, &accounts, || {
                kill_identity_tasks(identity.uid)?;
                run_as_identity(identity.uid, &|| clean_run_contents(run))?;
                reap_children()
                    .and_then(|()| remove_run_dirs(run))
                    .map_err(|e| e.to_string())?;
                // Setup or execution may have failed; the pair can still be
                // released once cleanup succeeds and no tasks remain.
                registry.release(identity.clone())
            })
        }
        _ => Err("identity mode requires an identity and a registry".to_string()),
    }
    .map_err(|e| SandboxError(format!("cannot clean up after the run: {e}")))?;
    outcome
}

/// Reads the launcher's reply until it closes the pipe or `deadline` passes.
fn read_until(fd: RawFd, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe {
            libc::poll(
                &mut pollfd as *mut libc::pollfd,
                1,
                remaining.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let error = errno();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no reply before the deadline",
            ));
        }
        let n = unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut _, buffer.len()) };
        if n < 0 {
            let error = errno();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if n == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buffer[..n as usize]);
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(io::Error::other("launcher reply too large"));
        }
    }
}

/// Serializes the launcher's reply. The header is one `key=value` line per
/// field and ends at the first empty line; everything after it is the log.
/// The identity is `uid,gid` or `none`; the launcher knows the pair it was
/// given, so the caller receives it back instead of guessing. The reason
/// of a failure is one line: each backslash is doubled and each line break
/// is written `\n` or `\r`, so a path quoted in the reason cannot split the
/// header.
fn encode_reply(
    outcome: &Result<RunOutcome, SandboxError>,
    identity: Option<(u32, u32)>,
) -> String {
    let identity = match identity {
        Some((uid, gid)) => format!("{uid},{gid}"),
        None => "none".to_string(),
    };
    match outcome {
        Ok(outcome) => format!(
            "status=ok\nexit_code={}\ntimed_out={}\nmemory_exceeded={}\ncpu_exceeded={}\nduration_ms={}\nidentity={}\n\n{}",
            outcome.exit_code,
            u8::from(outcome.timed_out),
            u8::from(outcome.memory_exceeded),
            u8::from(outcome.cpu_exceeded),
            outcome.duration_ms,
            identity,
            outcome.logs
        ),
        Err(error) => format!(
            "status=error\nidentity={identity}\nmessage={}\n\n",
            one_line(&error.to_string())
        ),
    }
}

/// A reason of a failure as one line: backslashes are doubled and line
/// breaks are written as `\n` and `\r`.
fn one_line(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Parses the launcher's reply. A malformed or missing field is an error
/// rather than a default, so a damaged reply never passes for a result.
fn parse_reply(reply: &[u8]) -> Result<RunOutcome, SandboxError> {
    let text = String::from_utf8_lossy(reply);
    let (header, logs) = text
        .split_once("\n\n")
        .ok_or_else(|| SandboxError("launcher reply is incomplete".to_string()))?;
    let mut fields = BTreeMap::new();
    for line in header.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| SandboxError("launcher reply has a malformed line".to_string()))?;
        if fields.insert(key.to_string(), value.to_string()).is_some() {
            return fail(format!("launcher reply repeats the field {key}"));
        }
    }
    let field = |key: &str| -> Result<&str, SandboxError> {
        fields
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| SandboxError(format!("launcher reply lacks {key}")))
    };
    let number = |key: &str| -> Result<i64, SandboxError> {
        field(key)?
            .parse()
            .map_err(|_| SandboxError(format!("launcher reply has a malformed {key}")))
    };
    let flag = |key: &str| -> Result<bool, SandboxError> {
        match field(key)? {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => fail(format!("launcher reply has a malformed {key}")),
        }
    };
    let identity = match field("identity")? {
        "none" => None,
        pair => {
            let (uid, gid) = pair.split_once(',').ok_or_else(|| {
                SandboxError("launcher reply has a malformed identity".to_string())
            })?;
            let uid = uid
                .parse()
                .map_err(|_| SandboxError("launcher reply has a malformed identity".to_string()))?;
            let gid = gid
                .parse()
                .map_err(|_| SandboxError("launcher reply has a malformed identity".to_string()))?;
            Some((uid, gid))
        }
    };
    if field("status")? == "error" {
        return fail(format!(
            "launcher process failed: {}",
            field("message").unwrap_or("unknown error")
        ));
    }
    if field("status")? != "ok" {
        return fail("launcher reply has a malformed status".to_string());
    }
    let outcome = RunOutcome {
        exit_code: i32::try_from(number("exit_code")?).map_err(|_| {
            SandboxError("launcher reply has an out-of-range exit_code".to_string())
        })?,
        timed_out: flag("timed_out")?,
        memory_exceeded: flag("memory_exceeded")?,
        cpu_exceeded: flag("cpu_exceeded")?,
        logs: logs.to_string(),
        duration_ms: number("duration_ms")?,
        identity,
    };
    Ok(outcome)
}

/// Terminates and reaps every child. As the subreaper receives each orphaned
/// descendant, repeating this step drains the whole tree.
fn terminate_descendants(timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let children = children_of_leader()?;
        if children.is_empty() {
            return Ok(());
        }
        for pid in children {
            // ESRCH: the child exited between the listing and the signal.
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0
                && errno().raw_os_error() != Some(libc::ESRCH)
            {
                return Err(errno());
            }
        }
        let _ = reap_children();
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "{} descendant(s) survived SIGKILL",
                children_of_leader()?.len()
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn reap_children() -> io::Result<()> {
    loop {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if rc > 0 {
            continue;
        }
        if rc == 0 || errno().raw_os_error() == Some(libc::ECHILD) {
            return Ok(());
        }
        return Err(errno());
    }
}

fn write_all(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = unsafe { libc::write(fd, bytes.as_ptr() as *const _, bytes.len()) };
        if n < 0 {
            let error = errno();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        bytes = &bytes[n as usize..];
    }
    Ok(())
}

/// Waits for a direct child for at most `timeout`, then kills it. Returns its
/// exit code. A stuck helper never blocks the launcher indefinitely.
fn wait_bounded(pid: libc::pid_t, timeout: Duration) -> Result<i32, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return Ok(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                -1
            });
        }
        if rc < 0 {
            return Err(format!("cannot wait for child {pid}: {}", errno()));
        }
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = unsafe { libc::waitpid(pid, &mut status, 0) };
            return Err(format!(
                "child {pid} did not finish within {timeout:?} and was killed"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Owners allowed for a sandbox directory: root, the launcher, and, only in a
/// user namespace that does not map UID 0, the overflow UID. In such a
/// namespace a directory owned by the host's root appears with the overflow
/// UID, and no process inside the namespace can assume that identity.
fn trusted_owner(uid: u32, launcher: u32) -> bool {
    if uid == 0 || uid == launcher {
        return true;
    }
    let initial_namespace = fs::read_to_string("/proc/self/uid_map")
        .map(|map| map.trim() == "0 0 4294967296")
        .unwrap_or(true);
    if initial_namespace {
        return false;
    }
    fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|overflow| overflow.trim().parse().ok())
        == Some(uid)
}

/// Checks every directory from `/` down to `path` itself. Each one must be a
/// real directory (not a symbolic link) owned by root or the launcher, and
/// must not be writable by other users unless it carries the sticky bit as
/// `/tmp` does: the sticky bit stops other users from renaming or replacing
/// an entry inside it. A directory that fails anywhere above the sandbox
/// would let another user swap a checked directory for one they control.
fn validate_ancestors(path: &Path) -> Result<(), SandboxError> {
    let launcher = unsafe { libc::geteuid() };
    let absolute = std::path::absolute(path).map_err(|e| SandboxError(e.to_string()))?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::RootDir => current = PathBuf::from("/"),
            std::path::Component::Normal(name) => current.push(name),
            _ => return fail(format!("{} is not a plain absolute path", path.display())),
        }
        let meta = fs::symlink_metadata(&current)
            .map_err(|e| SandboxError(format!("{}: {e}", current.display())))?;
        let mode = meta.permissions().mode();
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return fail(format!("{} must be a real directory", current.display()));
        }
        if !trusted_owner(meta.uid(), launcher) {
            return fail(format!(
                "{} is owned by UID {}, not by root or the launcher",
                current.display(),
                meta.uid()
            ));
        }
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            return fail(format!(
                "{} is writable by group or others without the sticky bit",
                current.display()
            ));
        }
    }
    Ok(())
}

/// The sandbox state lives below directories that no other user can replace.
fn validate_layout(request: &LaunchRequest) -> Result<(), SandboxError> {
    check_layout(request)?;
    let config = &request.config;
    validate_ancestors(&config.scratch_root)?;
    // The scratch root itself is never shared, sticky or not.
    require_private_dir(&config.scratch_root, unsafe { libc::geteuid() }).map_err(SandboxError)?;
    validate_ancestors(&config.registry_root)?;
    let lock_parent = config
        .lock_path
        .parent()
        .ok_or_else(|| SandboxError("CI lock has no parent directory".to_string()))?;
    validate_ancestors(lock_parent)?;
    if let Some(layout) = config.static_scratch {
        prepare_parents(&config.scratch_root)?;
        scratch_mounts::validate(&config.scratch_root, layout).map_err(SandboxError)?;
    }
    Ok(())
}

/// The three parent directories must be real directories owned by the
/// launcher that no other user can write to. The launcher never changes their
/// mode: a permissive directory is a configuration error.
fn prepare_parents(scratch_root: &Path) -> Result<(), SandboxError> {
    let owner = unsafe { libc::geteuid() };
    for parent in Scratch::parents(scratch_root) {
        require_private_dir(&parent, owner).map_err(SandboxError)?;
    }
    Ok(())
}

/// The parent directories hold nothing but run directories of reserved
/// identities; anything else blocks the launch.
fn require_only_reserved(
    scratch_root: &Path,
    registry: &IdentityRegistry,
) -> Result<(), SandboxError> {
    let reserved: Vec<String> = registry
        .reservations()
        .map_err(SandboxError)?
        .into_iter()
        .map(|r| r.uid.to_string())
        .collect();
    for parent in Scratch::parents(scratch_root) {
        for entry in fs::read_dir(&parent)
            .map_err(|e| SandboxError(format!("cannot inspect {}: {e}", parent.display())))?
        {
            let entry = entry.map_err(|e| SandboxError(e.to_string()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !reserved.contains(&name) {
                return fail(format!(
                    "{} holds an entry that belongs to no reserved identity: {name}",
                    parent.display()
                ));
            }
        }
    }
    Ok(())
}

/// Stale cleanup additionally requires proof that this launcher wrote the
/// reservation. Both IDs of a recorded pair are the reservation's UID.
fn reclaim_reservation(
    registry: &IdentityRegistry,
    reservation: &Reservation,
    accounts: &dyn Accounts,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if !reservation.proven {
        return Err(format!(
            "entry {} was not written by this launcher",
            reservation.uid
        ));
    }
    with_identity_cleanup(registry, reservation.uid, accounts, cleanup)
}

/// Guard UID-wide signalling and the rest of identity cleanup. A reservation
/// does not prove that a host account or group hasn't appeared since allocation.
fn with_identity_cleanup(
    registry: &IdentityRegistry,
    uid: u32,
    accounts: &dyn Accounts,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if !registry.allows(uid) {
        return Err(format!("identity {uid} is outside the run identity range"));
    }
    if has_host_entries(uid, accounts)? {
        return Err(format!(
            "identity {uid} now belongs to a host account or group"
        ));
    }
    cleanup()
}

/// Reservations left by an orchestrator that died. Every task of such an
/// identity is terminated first; then the identity cleans its own files. An
/// identity that cannot be reclaimed stays reserved and is never reused.
fn reclaim_orphans(
    registry: &IdentityRegistry,
    scratch_root: &Path,
    accounts: &LocalAccounts,
) -> Vec<String> {
    let mut problems = Vec::new();
    let reservations = match registry.reservations() {
        Ok(reservations) => reservations,
        Err(error) => {
            return vec![format!("cannot list reserved identities: {error}")];
        }
    };
    for reservation in reservations {
        let uid = reservation.uid;
        if let Err(error) = reclaim_reservation(registry, &reservation, accounts, || {
            reclaim_identity(registry, scratch_root, uid)
        }) {
            problems.push(format!(
                "reserved identity {uid} was not reclaimed: {error}"
            ));
        }
    }
    problems
}

fn reclaim_identity(
    registry: &IdentityRegistry,
    scratch_root: &Path,
    uid: u32,
) -> Result<(), String> {
    kill_identity_tasks(uid)?;
    let run = Scratch::under(scratch_root, &uid.to_string());
    finish_reclaim(
        &run,
        || run_as_identity(uid, &|| clean_run_contents(&run)),
        || registry.drop_reservation(uid),
    )
}

fn finish_reclaim(
    run: &Scratch,
    clean_contents: impl FnOnce() -> Result<(), String>,
    drop_reservation: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    clean_contents()?;
    remove_run_dirs(run).map_err(|e| e.to_string())?;
    drop_reservation()
}

/// Terminates every task running under `uid` and waits for them to go away.
/// Call only inside `with_identity_cleanup`. An unreadable process table is
/// an error rather than "no tasks".
fn kill_identity_tasks(uid: u32) -> Result<(), String> {
    for pid in scan_uid_tasks(uid)? {
        // ESRCH: the task exited between the scan and the signal.
        if unsafe { libc::kill(pid, libc::SIGKILL) } != 0
            && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(format!(
                "cannot signal task {pid} of identity {uid}: {}",
                io::Error::last_os_error()
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let tasks = scan_uid_tasks(uid)?;
        for pid in &tasks {
            // Reap zombies that were reparented to this process.
            unsafe {
                libc::waitpid(*pid, std::ptr::null_mut(), libc::WNOHANG);
            }
        }
        if tasks.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "identity {uid} still has {} live task(s) after SIGKILL",
                tasks.len()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Creates the run directories owned by the launcher and writable only by the
/// run's group: `root:<run gid>` with mode `0770`. No directory is ever
/// writable by other users.
pub(super) fn create_run_dirs(identity: &Identity, run: &Scratch) -> Result<(), SandboxError> {
    let gid = identity.gid;
    run_helper(
        &|gid| {
            if unsafe { libc::setgroups(1, &gid) } != 0 || unsafe { libc::setgid(gid) } != 0 {
                return Err(errno());
            }
            Ok(())
        },
        gid,
        &|| {
            for dir in run.dirs() {
                create_dir_exact(dir, 0o770)?;
            }
            Ok(())
        },
    )
    .map_err(SandboxError)
}

/// Creates a directory with exactly `mode`. `DirBuilder::mode` is masked by
/// the process umask, so the mode is set explicitly and verified afterwards.
fn create_dir_exact(dir: &Path, mode: u32) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(mode);
    builder.create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    let created = fs::symlink_metadata(dir)?;
    if !created.is_dir() || created.permissions().mode() & 0o777 != mode {
        return Err(io::Error::other(format!(
            "{} has mode {:o} instead of {mode:o}",
            dir.display(),
            created.permissions().mode() & 0o777
        )));
    }
    Ok(())
}

/// Runs `action` in a forked child after `prepare`, with a bounded wait.
fn run_helper<T: Copy>(
    prepare: &dyn Fn(T) -> io::Result<()>,
    argument: T,
    action: &dyn Fn() -> io::Result<()>,
) -> Result<(), String> {
    let pid = unsafe {
        match libc::fork() {
            -1 => return Err(format!("cannot fork the sandbox helper: {}", errno())),
            0 => {
                // The helper runs as the run identity or changes the group:
                // the caller's descriptors must not cross that boundary.
                if close_inherited(&[]).is_err() || prepare(argument).is_err() {
                    libc::_exit(1);
                }
                match action() {
                    Ok(()) => libc::_exit(0),
                    Err(_) => libc::_exit(2),
                }
            }
            pid => pid,
        }
    };
    match wait_bounded(pid, HELPER_TIMEOUT)? {
        0 => Ok(()),
        code => Err(format!("sandbox helper failed with status {code}")),
    }
}

/// Runs `action` in a forked child as the run identity. Needed because the
/// orchestrator cannot remove files inside directories that the run identity
/// created with mode 0700.
pub(super) fn run_as_identity(uid: u32, action: &dyn Fn() -> io::Result<()>) -> Result<(), String> {
    run_helper(&|uid: u32| descend_to_identity(uid, uid), uid, action)
}

/// Removes everything inside the run directories, keeping the directories.
/// A partially created run may be missing any of the three directories.
fn clean_run_contents(run: &Scratch) -> io::Result<()> {
    for dir in run.dirs() {
        // Scratch parents have already been validated and are not writable
        // by the run. Open the final component without following links, and
        // enumerate through that descriptor rather than reopening its path.
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
        {
            Ok(directory) => directory,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// Removes the run directories themselves; they must be empty.
fn remove_run_dirs(run: &Scratch) -> io::Result<()> {
    for dir in run.dirs() {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Spawning
// ---------------------------------------------------------------------------

/// Child-side descriptors kept until `exec`.
struct ChildFds {
    stdout: RawFd,
    stderr: RawFd,
    gate_read: RawFd,
    ready_write: RawFd,
    /// Read end of the checkout stream.
    checkout_read: RawFd,
}

/// Parent-side descriptors.
struct ParentFds {
    stdout: RawFd,
    stderr: RawFd,
    gate_write: RawFd,
    ready_read: RawFd,
    /// PID of the process that streams the checkout.
    sender: libc::pid_t,
}

fn make_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(errno());
    }
    Ok((fds[0], fds[1]))
}

/// Everything the child needs after `fork`; prepared before it.
struct ChildContext<'a> {
    fds: ChildFds,
    request: &'a LaunchRequest,
    /// The run's directories.
    run: &'a Scratch,
    mode: Mode,
    identity: Option<Identity>,
    /// Descriptor of the ruleset prepared before the fork.
    ruleset_fd: RawFd,
    fprog: libc::sock_fprog,
    /// Exact per-identity process limit; absent in policy validation.
    nproc: Option<u64>,
    exec: PreparedExec,
    parent_pid: libc::pid_t,
}

#[derive(Clone)]
struct PreparedExec {
    command: Vec<CString>,
    env: Vec<CString>,
}

/// Forks the child that confines itself and executes the command. Returns the
/// child PID and the parent-side pipes; the child is blocked on the gate.
fn spawn(
    request: &LaunchRequest,
    mode: Mode,
    identity: Option<&Identity>,
    run: &Scratch,
    nproc: Option<u64>,
) -> Result<(libc::pid_t, ParentFds), SandboxError> {
    let abi =
        landlock_abi().ok_or_else(|| SandboxError("Landlock is not available".to_string()))?;
    // Everything that needs the filesystem or allocation happens before the
    // fork; the child only issues syscalls. The ruleset descriptor is kept
    // across the descriptor cleanup and closed right after enforcement.
    let ruleset = landlock_policy::build_ruleset(run, abi)?;
    // The owner stays alive until the fork; the child inherits its copy.
    let ruleset = Option::<std::os::fd::OwnedFd>::from(ruleset)
        .ok_or_else(|| SandboxError("Landlock ruleset has no descriptor".to_string()))?;
    let ruleset_fd = ruleset.as_raw_fd();
    let filter = SyscallFilter::for_current_architecture().map_err(SandboxError)?;
    let fprog = filter.as_fprog();
    let exec = prepare_exec(request, run)?;
    let (stdout_read, stdout_write) = make_pipe().map_err(|_| "cannot create stdout pipe")?;
    let (stderr_read, stderr_write) = make_pipe().map_err(|_| "cannot create stderr pipe")?;
    let (gate_read, gate_write) = make_pipe().map_err(|_| "cannot create gate pipe")?;
    let (ready_read, ready_write) = make_pipe().map_err(|_| "cannot create ready pipe")?;
    // The checkout is streamed by a sender that reads it with the launcher's
    // privileges; the child receives it after the identity drop.
    let (checkout_read, checkout_write) = make_pipe().map_err(|_| "cannot create checkout pipe")?;
    let sender = match start_checkout_sender(&request.source, checkout_write, checkout_read) {
        Ok(sender) => sender,
        Err(error) => {
            close_fds(&[
                stdout_read,
                stderr_read,
                gate_write,
                ready_read,
                stdout_write,
                stderr_write,
                gate_read,
                ready_write,
                checkout_read,
                checkout_write,
            ]);
            return Err(error);
        }
    };
    let context = ChildContext {
        fds: ChildFds {
            stdout: stdout_write,
            stderr: stderr_write,
            gate_read,
            ready_write,
            checkout_read,
        },
        request,
        run,
        mode,
        identity: identity.cloned(),
        ruleset_fd,
        fprog,
        nproc,
        exec,
        parent_pid: std::process::id() as libc::pid_t,
    };
    let pid = unsafe {
        match libc::fork() {
            -1 => {
                close_fds(&[
                    stdout_read,
                    stderr_read,
                    gate_write,
                    ready_read,
                    stdout_write,
                    stderr_write,
                    gate_read,
                    ready_write,
                    checkout_read,
                    checkout_write,
                ]);
                return fail(format!("cannot fork the CI child: {}", errno()));
            }
            0 => child_main(context),
            pid => pid,
        }
    };
    drop(ruleset);
    // Only the child keeps its ends of the pipes; the parent must not hold them
    // open, or it would never see the end of the child's output.
    close_fds(&[
        stdout_write,
        stderr_write,
        gate_read,
        ready_write,
        checkout_read,
        checkout_write,
    ]);
    Ok((
        pid,
        ParentFds {
            stdout: stdout_read,
            stderr: stderr_read,
            gate_write,
            ready_read,
            sender,
        },
    ))
}

/// Only the sanitized environment and the command reach the child.
fn prepare_exec(request: &LaunchRequest, run: &Scratch) -> Result<PreparedExec, SandboxError> {
    let to_cstring = |value: &str| -> Result<CString, SandboxError> {
        CString::new(value)
            .map_err(|_| SandboxError("command or environment contains a NUL byte".to_string()))
    };
    if request.command.is_empty() {
        return fail("command cannot be empty");
    }
    let command = request
        .command
        .iter()
        .map(|arg| to_cstring(arg))
        .collect::<Result<_, _>>()?;
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for key in ci::SAFE_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                env.insert(key.to_string(), value);
            }
        }
    }
    env.entry("PATH".to_string())
        .or_insert_with(|| "/usr/local/bin:/usr/bin:/bin".to_string());
    env.insert("HOME".to_string(), run.home.to_string_lossy().to_string());
    env.insert("TMPDIR".to_string(), run.tmp.to_string_lossy().to_string());
    for (key, value) in &request.extra_env {
        if key.starts_with("CI_") || key == "PROJECT_ID" {
            env.insert(key.clone(), value.clone());
        }
    }
    let env = env
        .into_iter()
        .map(|(key, value)| to_cstring(&format!("{key}={value}")))
        .collect::<Result<_, _>>()?;
    Ok(PreparedExec { command, env })
}

fn errno() -> io::Error {
    io::Error::last_os_error()
}

// ---------------------------------------------------------------------------
// Parent side
// ---------------------------------------------------------------------------

/// Forks, verifies the confined child, runs it and terminates its whole tree.
fn execute(
    request: &LaunchRequest,
    mode: Mode,
    identity: Option<&Identity>,
    run: &Scratch,
) -> Result<RunOutcome, SandboxError> {
    let nproc = match mode {
        // A fresh identity owns no other task, so the limit is exact.
        Mode::UniqueIdentity => Some(request.limits.max_processes),
        // The caller shares its UID with unrelated processes; a limit here
        // would count them and could not be enforced exactly, so policy
        // validation leaves RLIMIT_NPROC alone.
        Mode::PolicyOnly => None,
    };
    // Configured before anything untrusted runs: a failure here means the
    // command is not executed, and the run directories are still cleaned.
    provision_git_config(run)
        .map_err(|error| SandboxError(format!("cannot configure the run's Git: {error}")))?;
    let started = Instant::now();
    let (pid, fds) = match spawn(request, mode, identity, run, nproc) {
        Ok(spawned) => spawned,
        Err(error) => {
            let _ = terminate_descendants(Duration::from_secs(2));
            return Err(error);
        }
    };
    let ParentFds {
        stdout,
        stderr,
        gate_write,
        ready_read,
        sender,
    } = fds;
    let HeldPipes {
        out,
        err,
        mut gate_write,
        mut ready_read,
    } = match HeldPipes::new(stdout, stderr, gate_write, ready_read) {
        Ok(pipes) => pipes,
        Err(error) => {
            kill_process_tree(pid as u32);
            ci::kill_process_group(pid as u32);
            reap(pid);
            reap(sender);
            return Err(error);
        }
    };
    let (mut out, mut err) = (out, err);

    let ready = await_ready(ready_read.raw(), Duration::from_secs(600));
    ready_read.close();
    match ready {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            kill_process_tree(pid as u32);
            ci::kill_process_group(pid as u32);
            reap(pid);
            // The child is gone, so the sender sees the end of the pipe.
            let _ = wait_bounded(sender, HELPER_TIMEOUT);
            let logs = drain_now(&mut [&mut out, &mut err]);
            return fail(format!(
                "the sandbox could not be established before exec: {}",
                tail(&logs, 512)
            ));
        }
    }
    // The child has received the whole checkout; the sender must have
    // finished cleanly.
    if wait_bounded(sender, HELPER_TIMEOUT).unwrap_or(-1) != 0 {
        kill_process_tree(pid as u32);
        reap(pid);
        return fail("the checkout could not be streamed to the child");
    }
    if let Err(error) = verify_child(pid, identity) {
        kill_process_tree(pid as u32);
        ci::kill_process_group(pid as u32);
        reap(pid);
        return fail(format!("confined child failed verification: {error}"));
    }
    // Release the child: it closes the gate and execs the command.
    if unsafe { libc::write(gate_write.raw(), b"g".as_ptr() as *const _, 1) } != 1 {
        kill_process_tree(pid as u32);
        ci::kill_process_group(pid as u32);
        reap(pid);
        return fail(format!("cannot release the CI child: {}", errno()));
    }
    gate_write.close();

    let monitor = monitor_run(
        pid,
        &mut out,
        &mut err,
        request.limits,
        request.timeout,
        started,
    );
    // Targets the supervised child's process group, not a UID. The launcher
    // handles any remaining tasks of the run identity during cleanup.
    ci::kill_process_group(pid as u32);
    let logs = bounded_logs(&out, &err, &monitor, request.timeout, request.limits);
    Ok(RunOutcome {
        exit_code: monitor.exit_code,
        timed_out: monitor.timed_out,
        memory_exceeded: monitor.memory_exceeded,
        cpu_exceeded: monitor.cpu_exceeded,
        logs,
        duration_ms: started.elapsed().as_millis() as i64,
        identity: identity.map(|id| (id.uid, id.gid)),
    })
}

struct HeldPipes {
    out: ci::PipeSlot,
    err: ci::PipeSlot,
    gate_write: HeldFd,
    ready_read: HeldFd,
}

impl HeldPipes {
    fn new(
        stdout: RawFd,
        stderr: RawFd,
        gate_write: RawFd,
        ready_read: RawFd,
    ) -> Result<Self, SandboxError> {
        let out = ci::PipeSlot::new(stdout).map_err(|e| SandboxError(e.to_string()))?;
        let err = ci::PipeSlot::new(stderr).map_err(|e| SandboxError(e.to_string()))?;
        Ok(Self {
            out,
            err,
            gate_write: HeldFd(Some(gate_write)),
            ready_read: HeldFd(Some(ready_read)),
        })
    }
}

struct HeldFd(Option<RawFd>);

impl HeldFd {
    fn raw(&self) -> RawFd {
        self.0.unwrap_or(-1)
    }

    fn close(&mut self) {
        if let Some(fd) = self.0.take() {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl Drop for HeldFd {
    fn drop(&mut self) {
        self.close();
    }
}

/// Waits for the child to report that confinement is complete.
fn await_ready(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let rc = unsafe {
            libc::poll(
                &mut pollfd as *mut libc::pollfd,
                1,
                remaining.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if rc < 0 {
            if errno().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(errno());
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "confinement timed out",
            ));
        }
        let mut byte = [0u8; 1];
        let n = unsafe { libc::read(fd, byte.as_mut_ptr() as *mut _, 1) };
        return Ok(n == 1);
    }
}

/// Reads `/proc/<pid>/status` of the blocked child before it executes anything.
fn verify_child(pid: libc::pid_t, identity: Option<&Identity>) -> Result<(), SandboxError> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| format!("cannot read the child's status: {e}"))?;
    let field = |key: &str| -> Result<String, String> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(|rest| rest.trim().to_string())
            .ok_or_else(|| format!("{key} missing from the child's status"))
    };
    let state = field("State:")?;
    if state.starts_with('Z') {
        return fail("child exited during setup");
    }
    for cap in ["CapEff:", "CapPrm:", "CapAmb:"] {
        if field(cap)? != "0000000000000000" {
            return fail(format!("{} is not empty", cap.trim_end_matches(':')));
        }
    }
    if field("NoNewPrivs:")? != "1" {
        return fail("no_new_privs is not set");
    }
    if field("Seccomp:")? != "2" {
        return fail("seccomp filter mode is not active");
    }
    if let Some(identity) = identity {
        let uids = field("Uid:")?;
        let expected = identity.uid.to_string();
        if uids.split_whitespace().any(|uid| uid != expected) {
            return fail(format!("child UID is {uids:?}, expected {expected}"));
        }
        let gids = field("Gid:")?;
        let expected_gid = identity.gid.to_string();
        if gids.split_whitespace().any(|gid| gid != expected_gid) {
            return fail(format!("child GID is {gids:?}, expected {expected_gid}"));
        }
        if !field("Groups:")?.is_empty() {
            return fail("child has supplementary groups");
        }
    }
    Ok(())
}

fn reap(pid: libc::pid_t) {
    unsafe {
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
}

fn drain_now(slots: &mut [&mut ci::PipeSlot]) -> String {
    for _ in 0..20 {
        ci::poll_pipes(slots, 20);
    }
    slots
        .iter()
        .map(|slot| String::from_utf8_lossy(&slot.buf).into_owned())
        .collect()
}

fn tail(text: &str, max: usize) -> String {
    let len = text.len();
    text[len.saturating_sub(max)..].to_string()
}

fn bounded_logs(
    out: &ci::PipeSlot,
    err: &ci::PipeSlot,
    monitor: &MonitorResult,
    timeout: Duration,
    limits: Limits,
) -> String {
    let mut logs = String::from_utf8_lossy(&out.buf).into_owned();
    logs.push_str(&String::from_utf8_lossy(&err.buf));
    if monitor.timed_out {
        logs.push_str(&format!("\nTIMEOUT after {}s", timeout.as_secs()));
    }
    if monitor.memory_exceeded {
        logs.push_str(&format!(
            "\nRESOURCE LIMIT EXCEEDED (memory > {} MB); sandbox terminated",
            limits.memory_mb
        ));
    }
    if monitor.cpu_exceeded {
        logs.push_str(&format!(
            "\nRESOURCE LIMIT EXCEEDED (cpu > {}s); sandbox terminated",
            limits.cpu_secs
        ));
    }
    ci::truncate_tail(logs)
}

#[derive(Debug)]
struct MonitorResult {
    exit_code: i32,
    timed_out: bool,
    memory_exceeded: bool,
    cpu_exceeded: bool,
}

/// Waits for the run while draining output, enforcing the timeout and the
/// aggregate memory/CPU watchdog of the run's process tree. A prototype run
/// has no cgroup to read from or to kill.
fn monitor_run(
    pid: libc::pid_t,
    out: &mut ci::PipeSlot,
    err: &mut ci::PipeSlot,
    limits: Limits,
    timeout: Duration,
    started: Instant,
) -> MonitorResult {
    let mut result = MonitorResult {
        exit_code: 0,
        timed_out: false,
        memory_exceeded: false,
        cpu_exceeded: false,
    };
    let mut exited = false;
    let mut drain_deadline: Option<Instant> = None;
    let memory_limit_kb = limits.memory_mb.saturating_mul(1024);
    let cpu_limit_usec = limits.cpu_secs.saturating_mul(1_000_000);
    let mut last_check = started;
    let mut peak_memory_kb = 0;
    let mut peak_cpu_usec = 0;
    while !exited || !(out.closed && err.closed) {
        if !exited {
            let mut status = 0;
            let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            let now = Instant::now();
            if rc == pid {
                if libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGXCPU {
                    // `RLIMIT_CPU` fired before the watchdog sampled the limit.
                    result.cpu_exceeded = true;
                    result.exit_code = 137;
                } else {
                    result.exit_code = if libc::WIFEXITED(status) {
                        libc::WEXITSTATUS(status)
                    } else {
                        -1
                    };
                }
                exited = true;
                ci::kill_process_group(pid as u32);
                drain_deadline = Some(now + Duration::from_millis(300));
            } else if rc < 0 {
                result.exit_code = -1;
                exited = true;
                kill_process_tree(pid as u32);
                ci::kill_process_group(pid as u32);
                drain_deadline = Some(now + Duration::from_millis(300));
            } else {
                let elapsed = now.duration_since(started);
                if elapsed >= timeout {
                    result.timed_out = true;
                    result.exit_code = 124;
                    exited = true;
                    kill_process_tree(pid as u32);
                    ci::kill_process_group(pid as u32);
                    reap(pid);
                    drain_deadline = Some(now + Duration::from_millis(300));
                } else {
                    if now.duration_since(last_check) >= Duration::from_millis(20) {
                        last_check = now;
                        let (rss_kb, cpu_usec) = process_tree_usage(pid as u32);
                        peak_memory_kb = peak_memory_kb.max(rss_kb);
                        peak_cpu_usec = peak_cpu_usec.max(cpu_usec);
                        if rss_kb > memory_limit_kb || cpu_usec >= cpu_limit_usec {
                            result.memory_exceeded = rss_kb > memory_limit_kb;
                            result.cpu_exceeded = cpu_usec >= cpu_limit_usec;
                            result.exit_code = 137;
                            exited = true;
                            kill_process_tree(pid as u32);
                            ci::kill_process_group(pid as u32);
                            reap(pid);
                            drain_deadline = Some(now + Duration::from_millis(300));
                        }
                    }
                    if !exited {
                        let remaining = (timeout - elapsed).as_millis().min(20) as i32;
                        ci::poll_pipes(&mut [out, err], remaining.max(1));
                    }
                }
            }
        }
        if !exited {
            continue;
        }
        if out.closed && err.closed {
            break;
        }
        let now = Instant::now();
        match drain_deadline {
            Some(deadline) if now < deadline => {
                let wait = (deadline - now).as_millis().min(20) as i32;
                ci::poll_pipes(&mut [out, err], wait.max(1));
            }
            _ => break,
        }
    }
    if peak_memory_kb > memory_limit_kb {
        result.memory_exceeded = true;
        if result.exit_code == 0 || result.exit_code == -1 {
            result.exit_code = 137;
        }
    }
    if peak_cpu_usec > cpu_limit_usec {
        result.cpu_exceeded = true;
        if result.exit_code == 0 {
            result.exit_code = 137;
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Child side (after fork, before exec)
// ---------------------------------------------------------------------------

fn child_main(context: ChildContext) -> ! {
    let ChildContext {
        fds,
        request,
        run,
        mode,
        identity,
        ruleset_fd,
        fprog,
        nproc,
        exec,
        parent_pid,
    } = context;
    let setup = || -> Result<(), (&'static str, io::Error)> {
        child_reset_signals().map_err(|e| ("reset signals", e))?;
        child_new_session().map_err(|e| ("new session", e))?;
        arm_parent_death(parent_pid).map_err(|e| ("parent-death signal", e))?;
        child_stdio(&fds).map_err(|e| ("stdio", e))?;
        child_close_others(&[
            0,
            1,
            2,
            fds.gate_read,
            fds.ready_write,
            ruleset_fd,
            fds.checkout_read,
        ])
        .map_err(|e| ("close inherited descriptors", e))?;
        child_rlimits(request.limits, nproc).map_err(|e| ("resource limits", e))?;
        match mode {
            Mode::UniqueIdentity => {
                let identity = identity
                    .as_ref()
                    .expect("identity is required in identity mode");
                child_identity(identity).map_err(|e| ("run identity", e))?;
            }
            Mode::PolicyOnly => {
                child_unprivileged().map_err(|e| ("unprivileged policy validation", e))?;
            }
        }
        // Changing credentials clears the parent-death signal; arm it again and
        // confirm it, so the run dies with the launcher.
        arm_parent_death(parent_pid).map_err(|e| ("parent-death signal after identity", e))?;
        // `RLIMIT_FSIZE` also bounds the trusted copy; a too-large checkout
        // must be reported, not kill the child silently with SIGXFSZ.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        }
        let copied = receive_checkout(&mut RawFdIo(fds.checkout_read), &run.workspace);
        unsafe {
            libc::close(fds.checkout_read);
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
        }
        copied.map_err(|e| ("receive checkout", e))?;
        std::env::set_current_dir(&run.workspace).map_err(|e| ("working directory", e))?;
        // The address-space limit comes last: until here the child still runs
        // the launcher's own (larger) address space and the copy may need
        // memory. The command starts fresh after `exec`.
        set_address_space_limit(request.limits).map_err(|e| ("address space limit", e))?;
        child_confine(ruleset_fd, &fprog).map_err(|e| ("confinement", e))?;
        child_announce_and_wait(&fds).map_err(|e| ("handshake", e))
    };
    if let Err((stage, error)) = setup() {
        report_failure(stage, &error.to_string());
        unsafe { libc::_exit(125) };
    }
    child_exec(&exec)
}

fn child_reset_signals() -> io::Result<()> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        if libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut()) != 0 {
            return Err(errno());
        }
        for signal in 1..=31 {
            if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
    }
    Ok(())
}

fn child_new_session() -> io::Result<()> {
    // Own session and process group, so the run can be signalled as a whole.
    if unsafe { libc::setsid() } == -1 {
        return Err(errno());
    }
    Ok(())
}

/// Backstop for the death of the launcher: the kernel kills this process
/// when the launcher exits. Must be the last credential-related step: the
/// kernel clears the parent-death signal whenever the credentials change,
/// so it is armed again after the identity drop.
fn arm_parent_death(parent_pid: libc::pid_t) -> io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
            return Err(errno());
        }
        let mut armed: libc::c_int = 0;
        if libc::prctl(libc::PR_GET_PDEATHSIG, &mut armed as *mut _, 0, 0, 0) != 0
            || armed != libc::SIGKILL
        {
            return Err(io::Error::other("parent-death signal is not armed"));
        }
        if libc::getppid() != parent_pid {
            return Err(io::Error::new(io::ErrorKind::NotFound, "parent exited"));
        }
    }
    Ok(())
}

/// stdin reads from `/dev/null`; stdout and stderr go to the parent's pipes.
fn child_stdio(fds: &ChildFds) -> io::Result<()> {
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null < 0 {
            return Err(errno());
        }
        dup2_and_close(null, 0)?;
        dup2_and_close(fds.stdout, 1)?;
        dup2_and_close(fds.stderr, 2)?;
    }
    Ok(())
}

fn dup2_and_close(from: RawFd, to: RawFd) -> io::Result<()> {
    unsafe {
        if from != to {
            if libc::dup2(from, to) == -1 {
                return Err(errno());
            }
            libc::close(from);
        }
    }
    Ok(())
}

/// Landlock does not restrict descriptors that are already open, so everything
/// except `keep` is closed and the kernel is asked to confirm the result.
fn child_close_others(keep: &[RawFd]) -> io::Result<()> {
    let mut sorted = keep.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let close_range = |first: u32, last: u32| unsafe {
        if first > last {
            return Ok(());
        }
        if libc::syscall(
            libc::SYS_close_range,
            first as libc::c_uint,
            last as libc::c_uint,
            CLOSE_RANGE_FLAGS,
        ) != 0
        {
            return Err(errno());
        }
        Ok(())
    };
    let mut previous = 2u32;
    for fd in &sorted {
        let fd = u32::try_from(*fd).map_err(|_| io::Error::other("fd"))?;
        close_range(previous + 1, fd.saturating_sub(1))?;
        previous = fd;
    }
    close_range(previous + 1, u32::MAX)?;
    // Prove it: nothing outside the keep set answers `F_GETFD`.
    let highest = sorted
        .iter()
        .filter(|fd| **fd >= 3)
        .copied()
        .max()
        .unwrap_or(2);
    for fd in 3..=highest {
        if sorted.contains(&fd) {
            continue;
        }
        let rc = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if rc >= 0 || errno().raw_os_error() != Some(libc::EBADF) {
            return Err(io::Error::other(format!(
                "descriptor {fd} survived the close"
            )));
        }
    }
    Ok(())
}

fn child_rlimits(limits: Limits, nproc: Option<u64>) -> io::Result<()> {
    let set = |resource: libc::__rlimit_resource_t, soft: u64, hard: u64| unsafe {
        let limit = libc::rlimit {
            rlim_cur: soft as libc::rlim_t,
            rlim_max: hard as libc::rlim_t,
        };
        if libc::setrlimit(resource, &limit) != 0 {
            Err(errno())
        } else {
            Ok(())
        }
    };
    set(libc::RLIMIT_CORE, 0, 0)?;
    set(
        libc::RLIMIT_CPU,
        limits.cpu_secs,
        limits.cpu_secs.saturating_add(1),
    )?;
    if let Some(nproc) = nproc {
        set(libc::RLIMIT_NPROC, nproc, nproc)?;
    }
    let file = limits.max_file_mb.saturating_mul(1024 * 1024);
    set(libc::RLIMIT_FSIZE, file, file)?;
    set(libc::RLIMIT_NOFILE, limits.max_files, limits.max_files)?;
    Ok(())
}

fn set_address_space_limit(limits: Limits) -> io::Result<()> {
    let memory = limits.memory_mb.saturating_mul(1024 * 1024);
    let limit = libc::rlimit {
        rlim_cur: memory as libc::rlim_t,
        rlim_max: memory as libc::rlim_t,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
        return Err(errno());
    }
    Ok(())
}

fn descend_to_identity(uid: u32, gid: u32) -> io::Result<()> {
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 {
            return Err(errno());
        }
        if libc::setgid(gid) != 0 {
            return Err(errno());
        }
        if libc::setuid(uid) != 0 {
            return Err(errno());
        }
    }
    Ok(())
}

fn status_field(status: &str, key: &str) -> io::Result<String> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|rest| rest.trim().to_string())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{key} missing")))
}

/// Drops to the run identity and proves it from the kernel's own report.
fn child_identity(identity: &Identity) -> io::Result<()> {
    descend_to_identity(identity.uid, identity.gid)?;
    let status = fs::read_to_string("/proc/self/status")?;
    let uid = status_field(&status, "Uid:")?;
    let gid = status_field(&status, "Gid:")?;
    let expected = identity.uid.to_string();
    if uid.split_whitespace().any(|v| v != expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UID not switched",
        ));
    }
    let expected_gid = identity.gid.to_string();
    if gid.split_whitespace().any(|v| v != expected_gid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "GID not switched",
        ));
    }
    if !status_field(&status, "Groups:")?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "groups not empty",
        ));
    }
    for cap in ["CapEff:", "CapPrm:", "CapAmb:"] {
        if status_field(&status, cap)? != "0000000000000000" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "capabilities kept",
            ));
        }
    }
    Ok(())
}

/// Policy validation must never run with privileges.
fn child_unprivileged() -> io::Result<()> {
    let status = fs::read_to_string("/proc/self/status")?;
    for cap in ["CapEff:", "CapPrm:", "CapAmb:"] {
        if status_field(&status, cap)? != "0000000000000000" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "privileged caller",
            ));
        }
    }
    if unsafe { libc::geteuid() } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "root caller",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Checkout transfer
// ---------------------------------------------------------------------------

/// Wire format of the checkout stream, sent by the launcher and received by
/// the child. Little-endian.
///
/// ```text
/// u8   kind: 0 end | 1 file | 2 directory | 3 end of directory | 4 symlink
/// for 1, 2 and 4: u32 name length, name bytes
/// for 2: u32 mode
/// for 1: u32 mode, u64 content length, content
/// for 4: u32 target length, target bytes
/// ```
///
/// The launcher reads the read-only checkout with its own privileges and
/// streams it through a pipe; the child receives it after dropping to the run
/// identity and creates every entry as that identity. The run therefore owns
/// its copy, the source never has to be readable by a run UID, and the source
/// is never opened by confined code.
const KIND_END: u8 = 0;
const KIND_FILE: u8 = 1;
const KIND_DIR: u8 = 2;
const KIND_DIR_END: u8 = 3;
const KIND_SYMLINK: u8 = 4;
const CHECKOUT_DEPTH_LIMIT: u32 = 64;
const CHECKOUT_FIELD_LIMIT: usize = 64 * 1024 * 1024;

/// Forks a sender that streams `source` to the write end of the checkout
/// pipe and returns its PID. The sender closes the read end first: it
/// inherits it, and a write would never see the end of the pipe while its own
/// copy is open. It inherits nothing else: every other descriptor of the
/// launcher is closed before the checkout is read.
fn start_checkout_sender(
    source: &Path,
    write_fd: RawFd,
    read_fd: RawFd,
) -> Result<libc::pid_t, SandboxError> {
    let pid = unsafe {
        match libc::fork() {
            -1 => return fail(format!("cannot fork the checkout sender: {}", errno())),
            0 => {
                libc::close(read_fd);
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                let sent = close_inherited(&[write_fd]).and_then(|()| {
                    send_checkout(source, &mut io::BufWriter::new(RawFdIo(write_fd)))
                });
                libc::_exit(if sent.is_ok() { 0 } else { 1 });
            }
            pid => pid,
        }
    };
    Ok(pid)
}

/// Opens a single component relative to its already opened parent. Callers
/// pass a normal path component, a directory entry name, or `.`.
fn open_at_no_links(
    parent: BorrowedFd<'_>,
    name: &CStr,
    flags: libc::c_int,
) -> io::Result<fs::File> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(errno());
    }
    // openat returned a fresh descriptor owned by this File.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

/// Anchors the source at `/` in the launcher's mount namespace. The caller
/// must supply the intended checkout path and trust the ancestor directories
/// and mount topology used to select it. An open directory descriptor pins
/// that directory, even if it is moved. The walk prevents symlink traversal;
/// it does not authorize paths, exclude mounts or hard links, or snapshot the
/// checkout against concurrent changes.
fn open_checkout_root(source: &Path) -> io::Result<fs::File> {
    let dir = open_dir_no_links(source)?;
    open_at_no_links(dir.as_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)
}

/// Pins a single directory component relative to an already pinned parent.
pub(super) fn open_dir_component(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<fs::File> {
    open_at_no_links(parent, name, libc::O_PATH | libc::O_DIRECTORY)
}

/// Pins a directory without following symlinks in any path component.
pub(super) fn open_dir_no_links(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Component;

    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(io::Error::other("directory path must be absolute"));
    }
    // O_PATH keeps ancestors searchable without requiring read/list rights.
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    let mut dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_NOFOLLOW)
        .open("/")?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(io::Error::other(
                "directory path contains a parent component",
            ));
        };
        let name = CString::new(name.as_encoded_bytes())
            .map_err(|_| io::Error::other("directory path contains a NUL byte"))?;
        dir = open_dir_component(dir.as_fd(), &name)?;
    }
    Ok(dir)
}

/// An opened directory stream that owns the descriptor used for all lookups.
struct CheckoutDir(*mut libc::DIR);

impl CheckoutDir {
    fn new(dir: fs::File) -> io::Result<Self> {
        let stream = unsafe { libc::fdopendir(dir.as_raw_fd()) };
        if stream.is_null() {
            return Err(errno());
        }
        // fdopendir takes ownership only on success; closedir now closes it.
        let _ = dir.into_raw_fd();
        Ok(Self(stream))
    }

    fn next_name(&mut self) -> io::Result<Option<CString>> {
        loop {
            // readdir leaves errno unchanged at EOF and sets it on error.
            let entry = unsafe {
                *libc::__errno_location() = 0;
                libc::readdir(self.0)
            };
            if entry.is_null() {
                let error = errno();
                return match error.raw_os_error() {
                    Some(0) => Ok(None),
                    _ => Err(error),
                };
            }
            // The name is NUL-terminated and valid until the next readdir.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            match name.to_bytes() {
                b"." | b".." => continue,
                bytes if bytes.is_empty() || bytes.contains(&b'/') => {
                    return Err(io::Error::other("checkout entry has an unsafe name"));
                }
                _ => return Ok(Some(name.to_owned())),
            }
        }
    }

    fn entry_kind(&self, name: &CStr) -> io::Result<libc::mode_t> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe {
            libc::fstatat(
                self.as_fd().as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(errno());
        }
        Ok(unsafe { stat.assume_init() }.st_mode & libc::S_IFMT)
    }

    fn read_link(&self, name: &CStr) -> io::Result<Vec<u8>> {
        let mut target = vec![0; 256];
        loop {
            let len = unsafe {
                libc::readlinkat(
                    self.as_fd().as_raw_fd(),
                    name.as_ptr(),
                    target.as_mut_ptr().cast(),
                    target.len(),
                )
            };
            if len < 0 {
                return Err(errno());
            }
            let len = len as usize;
            if len < target.len() {
                target.truncate(len);
                return Ok(target);
            }
            if target.len() > CHECKOUT_FIELD_LIMIT {
                return Err(io::Error::other("checkout link target too large"));
            }
            // Leave one extra byte to distinguish a target exactly at the
            // stream limit from a truncated result. readlinkat adds no NUL.
            target.resize((target.len() * 2).min(CHECKOUT_FIELD_LIMIT + 1), 0);
        }
    }
}

impl AsFd for CheckoutDir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // fdopendir was given a live descriptor, and only Drop closes it.
        unsafe { BorrowedFd::borrow_raw(libc::dirfd(self.0)) }
    }
}

impl Drop for CheckoutDir {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

/// A checkout file opened for reading.
struct OpenedFile {
    file: fs::File,
    mode: u32,
    len: u64,
}

/// Opens a regular file of the checkout without following a symbolic link
/// and refuses anything the descriptor turns out not to be: a regular file
/// swapped for a link between listing and opening fails the launch instead of
/// streaming what the link points at. `O_NONBLOCK` keeps a swapped-in FIFO
/// from blocking the launcher.
fn open_checkout_file(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<OpenedFile> {
    let file = open_at_no_links(parent, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{name:?} is not a regular file")));
    }
    Ok(OpenedFile {
        file,
        mode: meta.permissions().mode() & 0o777,
        len: meta.len(),
    })
}

fn put_u32(out: &mut impl Write, value: u32) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

fn put_u64(out: &mut impl Write, value: u64) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

fn put_bytes(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    put_u32(
        out,
        u32::try_from(bytes.len()).map_err(|_| io::Error::other("entry too large"))?,
    )?;
    out.write_all(bytes)
}

/// Sends the checkout: directories are bracketed by an end marker so the
/// receiver needs no look-ahead. Anything but files, directories and symbolic
/// links is refused.
///
/// One directory stream per level keeps traversal anchored to opened
/// directories and avoids collecting or sorting whole directory listings.
/// Files are streamed up to the length reported by their opened descriptors.
fn send_checkout(source: &Path, out: &mut impl Write) -> io::Result<()> {
    fn walk(dir: fs::File, out: &mut impl Write, depth: u32) -> io::Result<()> {
        if depth > CHECKOUT_DEPTH_LIMIT {
            return Err(io::Error::other("checkout too deep"));
        }
        let mut dir = CheckoutDir::new(dir)?;
        while let Some(name) = dir.next_name()? {
            match dir.entry_kind(&name)? {
                libc::S_IFLNK => {
                    let target = dir.read_link(&name)?;
                    out.write_all(&[KIND_SYMLINK])?;
                    put_bytes(out, name.to_bytes())?;
                    put_bytes(out, &target)?;
                }
                libc::S_IFDIR => {
                    let child =
                        open_at_no_links(dir.as_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
                    let mode = child.metadata()?.mode() & 0o777;
                    out.write_all(&[KIND_DIR])?;
                    put_bytes(out, name.to_bytes())?;
                    put_u32(out, mode)?;
                    walk(child, out, depth + 1)?;
                    out.write_all(&[KIND_DIR_END])?;
                }
                libc::S_IFREG => {
                    let opened = open_checkout_file(dir.as_fd(), &name)?;
                    out.write_all(&[KIND_FILE])?;
                    put_bytes(out, name.to_bytes())?;
                    put_u32(out, opened.mode)?;
                    put_u64(out, opened.len)?;
                    let copied = io::copy(&mut opened.file.take(opened.len), out)?;
                    if copied != opened.len {
                        return Err(io::Error::other(format!(
                            "{name:?} changed while it was sent"
                        )));
                    }
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "checkout contains a special file: {name:?}"
                    )));
                }
            }
        }
        Ok(())
    }
    walk(open_checkout_root(source)?, out, 0)?;
    out.write_all(&[KIND_END])
}

/// A raw descriptor that reads or writes in a loop; it never closes the
/// descriptor.
struct RawFdIo(RawFd);

impl Read for RawFdIo {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = unsafe { libc::read(self.0, buffer.as_mut_ptr() as *mut _, buffer.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let error = errno();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Write for RawFdIo {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        loop {
            let n = unsafe { libc::write(self.0, buffer.as_ptr() as *const _, buffer.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let error = errno();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CheckoutReader<R: Read> {
    fd: R,
}

impl<R: Read> CheckoutReader<R> {
    fn byte(&mut self) -> io::Result<u8> {
        let mut buffer = [0u8; 1];
        self.fd.read_exact(&mut buffer)?;
        Ok(buffer[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        let mut buffer = [0u8; 4];
        self.fd.read_exact(&mut buffer)?;
        Ok(u32::from_le_bytes(buffer))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let mut buffer = [0u8; 8];
        self.fd.read_exact(&mut buffer)?;
        Ok(u64::from_le_bytes(buffer))
    }

    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.u32()?;
        if len as usize > CHECKOUT_FIELD_LIMIT {
            return Err(io::Error::other("checkout entry name or link too large"));
        }
        let mut buffer = vec![0u8; len as usize];
        self.fd.read_exact(&mut buffer)?;
        Ok(buffer)
    }
}

/// Creates the received entries below `destination` as the calling identity.
/// A stream that ends before its end marker, or that names an unsafe entry,
/// is an error; nothing is then executed.
fn receive_checkout(fd: &mut impl Read, destination: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStringExt;
    fn entry<R: Read>(reader: &mut CheckoutReader<R>, base: &Path, depth: u32) -> io::Result<bool> {
        if depth > CHECKOUT_DEPTH_LIMIT {
            return Err(io::Error::other("checkout too deep"));
        }
        let path;
        match reader.byte()? {
            KIND_END => return Ok(false),
            KIND_DIR_END => return Ok(false),
            KIND_DIR => {
                path = base.join(std::ffi::OsString::from_vec(safe_entry(reader.bytes()?)?));
                // The copy belongs to the run. A source directory without the
                // owner's write bit (Git never creates one) could not receive
                // its children, and one without read/execute could not be
                // entered; the run's own rights are always granted.
                create_dir_exact(&path, reader.u32()? | 0o700)?;
                while entry(reader, &path, depth + 1)? {}
            }
            KIND_FILE => {
                path = base.join(std::ffi::OsString::from_vec(safe_entry(reader.bytes()?)?));
                let mode = reader.u32()?;
                let len = reader.u64()?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                let mut remaining = len;
                let mut buffer = [0u8; 64 * 1024];
                while remaining > 0 {
                    let want = remaining.min(buffer.len() as u64) as usize;
                    reader.fd.read_exact(&mut buffer[..want])?;
                    file.write_all(&buffer[..want])?;
                    remaining -= want as u64;
                }
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            }
            KIND_SYMLINK => {
                path = base.join(std::ffi::OsString::from_vec(safe_entry(reader.bytes()?)?));
                // Links are created as they are; inside the sandbox the kernel
                // resolves them and Landlock decides what they may reach.
                let target = reader.bytes()?;
                std::os::unix::fs::symlink(std::ffi::OsString::from_vec(target), &path)?;
            }
            other => return Err(io::Error::other(format!("unknown checkout entry {other}"))),
        }
        Ok(true)
    }
    let mut reader = CheckoutReader { fd };
    while entry(&mut reader, destination, 0)? {}
    Ok(())
}

/// The name of a received entry must be safe as well; the sender is trusted,
/// the check is free.
fn safe_entry(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::other("checkout entry has an unsafe name"));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Git in the project directory
// ---------------------------------------------------------------------------

/// Name of the run's global Git configuration, in the run's home directory.
const GIT_GLOBAL_CONFIG: &str = ".gitconfig";

/// Writes the run's global Git configuration: one `safe.directory` entry
/// that names the run's workspace, and nothing else.
///
/// Git refuses a repository whose worktree, git directory or gitfile
/// belongs to another user. The run directories belong to the launcher, so
/// under a unique run identity Git would refuse every repository at the
/// root of the checkout, which is the command's working directory. Git
/// accepts an exact path from its protected configuration, and a run's
/// global configuration is protected. This entry names the directory the
/// launcher itself created and trusts. It is not a wildcard and names no
/// other directory, so Git still refuses a repository in the run's home or
/// temporary directory. The file lives in the run's home and is removed
/// with it; the launcher reads and changes no configuration outside the
/// run. The run could write this file itself: its home is writable by the
/// run. This is compatibility for the command, not a privilege.
fn provision_git_config(run: &Scratch) -> io::Result<()> {
    // Git compares the entry with the physical path of the worktree.
    let workspace = fs::canonicalize(&run.workspace)?;
    let mut content = Vec::new();
    content.extend_from_slice(
        b"# Provisioned by the Agentic Heaven CI launcher; removed with the run.\n\
          [safe]\n\tdirectory = ",
    );
    content.extend_from_slice(&git_config_value(&workspace)?);
    content.push(b'\n');
    let path = run.home.join(GIT_GLOBAL_CONFIG);
    // Created for this run only: an entry that is already there is not ours.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    // The launcher's umask must not decide whether the run can read this.
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o644) } != 0 {
        return Err(errno());
    }
    let created = file.metadata()?;
    if !created.is_file() || created.mode() & 0o777 != 0o644 {
        return Err(io::Error::other(format!(
            "{} is not a regular file the run can read",
            path.display()
        )));
    }
    file.write_all(&content)
}

/// A path as a quoted Git configuration value, which Git reads back as the
/// same bytes. Inside quotes only the quote and the backslash are special.
/// A control character cannot be represented there. Git treats a value
/// that ends in `/*` as a pattern for everything below it, so to name
/// exactly one directory whatever the version, any path ending in `*` is
/// refused as well.
fn git_config_value(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.last() == Some(&b'*') {
        return Err(io::Error::other(format!(
            "the workspace path {} would be a Git pattern",
            path.display()
        )));
    }
    let mut value = vec![b'"'];
    for &byte in bytes {
        match byte {
            b'"' => value.extend_from_slice(b"\\\""),
            b'\\' => value.extend_from_slice(b"\\\\"),
            0x00..=0x1f | 0x7f => {
                return Err(io::Error::other(format!(
                    "the workspace path {} contains a control character",
                    path.display()
                )))
            }
            byte => value.push(byte),
        }
    }
    value.push(b'"');
    Ok(value)
}

/// Applies `no_new_privs`, the Landlock ruleset prepared before the fork and
/// the seccomp filter, and proves from the kernel that all three are active.
fn child_confine(ruleset_fd: RawFd, fprog: &libc::sock_fprog) -> io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(errno());
        }
        // The ruleset was built with HardRequirement, so the kernel either
        // enforces all of it or refuses; there is no partial state.
        if libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset_fd as libc::c_uint,
            0 as libc::c_uint,
        ) != 0
        {
            return Err(errno());
        }
        libc::close(ruleset_fd);
        if libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, fprog) != 0 {
            return Err(errno());
        }
        if libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) != libc::SECCOMP_MODE_FILTER as libc::c_int
        {
            return Err(io::Error::other("seccomp filter not active"));
        }
        if libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1 {
            return Err(io::Error::other("no_new_privs not active"));
        }
    }
    Ok(())
}

/// Tells the parent that confinement is complete, then waits for its release.
fn child_announce_and_wait(fds: &ChildFds) -> io::Result<()> {
    unsafe {
        if libc::write(fds.ready_write, b"r".as_ptr() as *const _, 1) != 1 {
            return Err(errno());
        }
        let mut byte = [0u8; 1];
        if libc::read(fds.gate_read, byte.as_mut_ptr() as *mut _, 1) != 1 {
            return Err(errno());
        }
        libc::close(fds.gate_read);
        libc::close(fds.ready_write);
    }
    Ok(())
}

fn child_exec(exec: &PreparedExec) -> ! {
    // Nothing but the command's own descriptors reaches the untrusted
    // program; a descriptor that survives stops the launch.
    if let Err(error) = child_close_others(&[0, 1, 2]) {
        report_failure("final descriptor check", &error.to_string());
        unsafe {
            libc::_exit(125);
        }
    }
    unsafe {
        let argv: Vec<*const libc::c_char> = exec
            .command
            .iter()
            .map(|arg| arg.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let envp: Vec<*const libc::c_char> = exec
            .env
            .iter()
            .map(|entry| entry.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        for path in candidate_paths(&exec.command[0], &exec.env) {
            let path = match CString::new(path) {
                Ok(path) => path,
                Err(_) => continue,
            };
            libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
            match errno().raw_os_error() {
                Some(libc::ENOENT) | Some(libc::ENOTDIR) | Some(libc::EACCES) => continue,
                _ => {}
            }
        }
    }
    report_failure("exec", &errno().to_string());
    unsafe { libc::_exit(127) }
}

/// Absolute paths are used as given; bare names are searched in the sanitized
/// `PATH`, which keeps execution inside the Landlock-executable directories.
fn candidate_paths(command: &CString, env: &[CString]) -> Vec<String> {
    let text = String::from_utf8_lossy(command.to_bytes()).into_owned();
    if text.contains('/') {
        return vec![text];
    }
    let path = env
        .iter()
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry.to_bytes()).into_owned();
            entry.strip_prefix("PATH=").map(str::to_string)
        })
        .next()
        .unwrap_or_else(|| "/usr/bin:/bin".to_string());
    path.split(':')
        .map(|dir| {
            if dir.is_empty() {
                format!("./{text}")
            } else {
                format!("{dir}/{text}")
            }
        })
        .collect()
}

/// Writes a fixed stage name and an error to the parent's stderr pipe.
fn report_failure(stage: &str, error: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(
        format!("agentic-heaven-sandbox: setup failed at {stage}: {error}\n").as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::prototype::test_support::temp_dir;

    #[test]
    fn a_kernel_shortfall_leaves_no_run_state() {
        let root = temp_dir("preflight-refusal");
        let request = LaunchRequest {
            config: SandboxConfig::under(&root),
            source: root.join("checkout"),
            command: vec!["/bin/true".into()],
            extra_env: vec![],
            limits: Limits::default(),
            timeout: Duration::from_secs(1),
        };
        fs::create_dir(&request.source).unwrap();
        for mode in [Mode::UniqueIdentity, Mode::PolicyOnly] {
            let error = run_with_probe(&request, mode, || SandboxCapabilities {
                close_range: Err("test: close_range unavailable".into()),
                ..SandboxCapabilities::probe()
            })
            .expect_err("missing close_range must block launch");
            assert!(error.0.contains("test: close_range unavailable"));
            assert!(!request.config.lock_path.exists());
            assert!(!request.config.registry_root.exists());
            assert!(!request.config.scratch_root.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// Nothing of the parent survives a `fork` into a helper or launcher
    /// process: only the descriptors it is told to keep stay open.
    #[test]
    fn a_forked_process_closes_the_inherited_descriptors() {
        let (read, write) = make_pipe().unwrap();
        let duplicated = unsafe { libc::fcntl(write, libc::F_DUPFD, 300) };
        assert!(duplicated >= 300);
        let (kept_read, kept_write) = make_pipe().unwrap();
        let verdict = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => {
                    let closed = close_inherited(&[kept_write]);
                    let mut open: Vec<u32> = open_descriptors()
                        .unwrap_or_else(|_| vec![u32::MAX])
                        .into_iter()
                        .filter(|fd| *fd >= 3)
                        .collect();
                    open.sort_unstable();
                    let expected = vec![kept_write as u32];
                    libc::_exit(i32::from(closed.is_err() || open != expected));
                }
                pid => pid,
            }
        };
        close_fds(&[read, write, duplicated, kept_read, kept_write]);
        assert_eq!(wait_bounded(verdict, HELPER_TIMEOUT), Ok(0));
    }

    /// A helper that never finishes is killed once its wait bound expires.
    /// The parent refuses root, any capability and unknown privileges before
    /// policy validation creates anything.
    #[test]
    fn policy_validation_refuses_privileged_callers_in_the_parent() {
        let unprivileged = Privileges {
            euid: 1000,
            egid: 1000,
            can_setuid: false,
            can_setgid: false,
            can_signal_other_users: false,
        };
        assert_eq!(policy_only_caller(Some(unprivileged)), Ok(()));
        for privileges in [
            Privileges {
                euid: 0,
                ..unprivileged
            },
            Privileges {
                can_setuid: true,
                ..unprivileged
            },
            Privileges {
                can_signal_other_users: true,
                ..unprivileged
            },
        ] {
            let error = policy_only_caller(Some(privileges)).expect_err("privileged caller");
            assert!(
                error.contains("root") || error.contains("capabilities"),
                "{error}"
            );
        }
        let error = policy_only_caller(None).expect_err("unknown privileges");
        assert!(error.contains("unknown"), "{error}");
    }

    /// The umask must not widen the permissions of a run directory.
    #[test]
    fn run_directories_get_their_exact_mode_despite_the_umask() {
        let root = temp_dir("run-dir-mode");
        unsafe {
            let previous = libc::umask(0o022);
            let run = Scratch::under(&root, "run");
            let created = (|| {
                fs::create_dir_all(root.join("workspace"))?;
                create_dir_exact(&run.workspace, 0o770)
            })();
            libc::umask(previous);
            created.expect("create run directory");
            assert_eq!(
                fs::symlink_metadata(&run.workspace)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o770
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_stuck_helper_is_killed_after_the_wait_bound() {
        let pid = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => loop {
                    libc::pause();
                },
                pid => pid,
            }
        };
        let started = Instant::now();
        let error = wait_bounded(pid, Duration::from_millis(200)).expect_err("helper never exits");
        assert!(error.contains("killed"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // The helper is gone and reaped: its PID no longer exists.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "the stuck helper survived"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    struct MockAccounts(Result<bool, &'static str>, Result<bool, &'static str>);

    impl Accounts for MockAccounts {
        fn has_account(&self, uid: u32) -> Result<bool, String> {
            assert_eq!(uid, 200000);
            self.0.map_err(str::to_owned)
        }

        fn has_group(&self, gid: u32) -> Result<bool, String> {
            assert_eq!(gid, 200000);
            self.1.map_err(str::to_owned)
        }
    }

    #[test]
    fn reclaim_finishes_partial_scratch_without_following_links() {
        let root = temp_dir("reclaim-partial");
        let registry = IdentityRegistry::new(&root.join("registry"), 200000..200001, unsafe {
            (libc::getuid(), libc::getgid())
        })
        .unwrap();
        let identity = registry
            .allocate_with(&|_| Ok(0), &MockAccounts(Ok(false), Ok(false)))
            .unwrap();
        let run = Scratch::under(&root, &identity.uid.to_string());
        for parent in Scratch::parents(&root) {
            fs::create_dir(parent).unwrap();
        }
        let other = root.join("untouched");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("keep"), "fixture").unwrap();
        std::os::unix::fs::symlink(&other, &run.workspace).unwrap();
        let finish = || {
            finish_reclaim(
                &run,
                || clean_run_contents(&run).map_err(|e| e.to_string()),
                || registry.drop_reservation_with(identity.uid, &|_| Ok(0)),
            )
        };
        assert!(finish().is_err());
        assert!(registry.is_proven(identity.uid).unwrap());
        assert!(other.join("keep").is_file());

        fs::remove_file(&run.workspace).unwrap();
        fs::create_dir(&run.workspace).unwrap();
        fs::write(run.workspace.join("output"), "fixture").unwrap();
        std::os::unix::fs::symlink(&other, run.workspace.join("link")).unwrap();
        finish().unwrap();
        assert!(registry.reservations().unwrap().is_empty());
        assert!(!run.workspace.exists());
        assert!(other.join("keep").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_account_source_controls_allocation_and_cleanup() {
        const FILES: &str = "passwd: files # local\ngroup: files\nhosts: files dns\n";
        let root = temp_dir("local-account-source");
        let etc = root.join("etc");
        fs::create_dir(&etc).unwrap();
        let owner = unsafe { libc::getuid() };
        let config = etc.join("nsswitch.conf");
        let passwd = etc.join("passwd");
        let group = etc.join("group");
        fs::write(&config, FILES).unwrap();
        fs::write(&passwd, "fixture:x:200000:200001::/:/bin/false\n").unwrap();
        fs::write(&group, "fixture:x:200002:\n").unwrap();
        let registry_root = root.join("registry");
        let registry = IdentityRegistry::new(&registry_root, 200000..200004, unsafe {
            (owner, libc::getgid())
        })
        .unwrap();
        let accounts = LocalAccounts::load_from(&etc, owner).unwrap();
        let pair = registry.allocate_with(&|_| Ok(0), &accounts).unwrap();
        assert_eq!(
            pair.uid, 200003,
            "skip local UID, primary GID and group GID"
        );
        let scratch = root.join("scratch");
        fs::write(&scratch, "fixture").unwrap();
        let reservation = registry.reservations().unwrap().remove(0);

        // This local primary GID now collides with the existing reservation.
        fs::write(&passwd, "fixture:x:200000:200003::/:/bin/false\n").unwrap();
        let accounts = LocalAccounts::load_from(&etc, owner).unwrap();
        let msg = "cleanup must not start";
        assert!(with_identity_cleanup(&registry, pair.uid, &accounts, || panic!("{msg}")).is_err());
        assert!(
            reclaim_reservation(&registry, &reservation, &accounts, || panic!("{msg}")).is_err()
        );

        let cursor = fs::read(registry_root.join("next-identity")).unwrap();
        for unsupported in [
            "passwd: directory files\ngroup: files\n",
            "passwd: directory\ngroup: files\n",
            "passwd: files\ngroup: files\ninitgroups: directory\n",
            "passwd: files\ngroup: files\npasswd: files\n",
            "passwd: files\n",
            "passwd: files [UNAVAIL=continue]\ngroup: files\n",
        ] {
            fs::write(&config, unsupported).unwrap();
            // There is no libc fallback, even if it would return a negative.
            let allocation = LocalAccounts::load_from(&etc, owner).and_then(|accounts| {
                registry.allocate_with(&|_| panic!("must not scan tasks"), &accounts)
            });
            assert!(allocation.unwrap_err().contains("unavailable"));
            let reclaim = LocalAccounts::load_from(&etc, owner).and_then(|accounts| {
                reclaim_reservation(&registry, &reservation, &accounts, || panic!("{msg}"))
            });
            assert!(reclaim.unwrap_err().contains("unavailable"));
            assert_eq!(registry.reservations().unwrap(), vec![reservation.clone()]);
            assert_eq!(
                fs::read(registry_root.join("next-identity")).unwrap(),
                cursor
            );
            assert_eq!(fs::read_to_string(&scratch).unwrap(), "fixture");
        }

        fs::write(&config, FILES).unwrap();
        fs::remove_file(&group).unwrap();
        assert!(LocalAccounts::load_from(&etc, owner).is_err());
        std::os::unix::fs::symlink(&scratch, &group).unwrap();
        assert!(LocalAccounts::load_from(&etc, owner).is_err());
        fs::remove_file(&group).unwrap();
        fs::write(&group, "fixture:x:unparseable:\n").unwrap();
        assert!(LocalAccounts::load_from(&etc, owner).is_err());
        fs::write(&group, "fixture:x:200002:\n").unwrap();
        fs::set_permissions(&group, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(LocalAccounts::load_from(&etc, owner).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn identity_cleanup_requires_both_namespaces_to_report_no_entry() {
        let root = temp_dir("identity-cleanup-accounts");
        let caller = unsafe { (libc::geteuid(), libc::getegid()) };
        let registry = IdentityRegistry::new(&root, 200000..200003, caller).unwrap();
        let reservation = Reservation {
            uid: 200000,
            proven: true,
        };
        for (uid, gid, rejection) in [
            (Ok(true), Ok(false), Some("host account or group")),
            (Ok(false), Ok(true), Some("host account or group")),
            (Ok(true), Ok(true), Some("host account or group")),
            (
                Err("passwd unavailable"),
                Ok(false),
                Some("passwd unavailable"),
            ),
            (
                Ok(false),
                Err("group unavailable"),
                Some("group unavailable"),
            ),
            (Ok(false), Ok(false), None),
        ] {
            let accounts = MockAccounts(uid, gid);
            for stale in [false, true] {
                let mut actions = 0;
                let cleanup = || {
                    actions += 1;
                    Ok(())
                };
                let result = if stale {
                    reclaim_reservation(&registry, &reservation, &accounts, cleanup)
                } else {
                    with_identity_cleanup(&registry, reservation.uid, &accounts, cleanup)
                };
                match rejection {
                    Some(reason) => {
                        let error = result.expect_err("cleanup must be refused");
                        assert!(error.contains(reason), "{error}");
                        assert_eq!(actions, 0);
                    }
                    None => {
                        result.expect("cleanup can proceed when both IDs are absent");
                        assert_eq!(actions, 1);
                    }
                }
            }
        }
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn reclamation_requires_proven_in_range_reservations_before_checking_accounts() {
        let root = temp_dir("reclaim-reservation");
        let caller = unsafe { (libc::geteuid(), libc::getegid()) };
        let registry = IdentityRegistry::new(&root, 200000..200003, caller).unwrap();
        for (uid, proven, reason) in [
            (200001, false, "not written by this launcher"),
            (200003, true, "outside the run identity range"),
        ] {
            // Any lookup with these IDs would panic in the mock.
            let error = reclaim_reservation(
                &registry,
                &Reservation { uid, proven },
                &MockAccounts(Ok(false), Ok(false)),
                || panic!("cleanup must not run"),
            )
            .expect_err("reservation must be refused");
            assert!(error.contains(reason), "{error}");
        }
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn static_scratch_is_opt_in_and_refuses_ordinary_directories() {
        use super::scratch_mounts::MountLimit;

        let root = temp_dir("static-scratch-layout");
        let config = SandboxConfig::under(&root);
        let source = root.join("checkout");
        for dir in [&config.scratch_root, &config.registry_root, &source] {
            fs::create_dir(dir).unwrap();
        }
        for dir in Scratch::parents(&config.scratch_root) {
            fs::create_dir(dir).unwrap();
        }
        let mut request = LaunchRequest {
            config,
            limits: Limits::default(),
            source,
            command: Vec::new(),
            extra_env: Vec::new(),
            timeout: Duration::from_secs(1),
        };
        validate_layout(&request).expect("ordinary directories remain valid in fixture mode");
        let limit = MountLimit {
            bytes: 1 << 20,
            inodes: 256,
        };
        request.config = request.config.with_static_scratch(StaticScratch {
            workspace: limit,
            home: limit,
            tmp: limit,
        });
        let error = validate_layout(&request).expect_err("static layout must reject directories");
        assert!(error.0.starts_with("scratch workspace:"), "{error}");

        let workspace = request.config.scratch_root.join("workspace");
        fs::remove_dir(&workspace).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), &workspace).unwrap();
        let error =
            validate_layout(&request).expect_err("static layout must reject dangling links");
        assert!(error.0.contains("must be a real directory"), "{error}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scratch_parents_must_be_private_real_directories() {
        let root = temp_dir("scratch-parents");
        for parent in Scratch::parents(&root) {
            fs::create_dir(&parent).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        }
        prepare_parents(&root).expect("private directories are accepted");
        // A parent writable by others is refused and left as it is.
        fs::set_permissions(root.join("workspace"), fs::Permissions::from_mode(0o775)).unwrap();
        let error = prepare_parents(&root).expect_err("group-writable parent");
        assert!(
            error.to_string().contains("writable by group or others"),
            "{error}"
        );
        assert_eq!(
            fs::symlink_metadata(root.join("workspace"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o775,
            "the launcher must not change the mode"
        );
        // A symbolic link in place of a parent is refused.
        fs::set_permissions(root.join("workspace"), fs::Permissions::from_mode(0o755)).unwrap();
        let decoy = temp_dir("scratch-parents-decoy");
        fs::remove_dir(root.join("tmp")).unwrap();
        std::os::unix::fs::symlink(&decoy, root.join("tmp")).unwrap();
        let error = prepare_parents(&root).expect_err("symlinked parent");
        assert!(error.to_string().contains("real directory"), "{error}");
        assert!(decoy.read_dir().unwrap().next().is_none());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&decoy).unwrap();
    }

    #[test]
    fn an_unknown_reservation_listing_blocks_the_launch() {
        let root = temp_dir("scratch-foreign");
        for parent in Scratch::parents(&root) {
            fs::create_dir(&parent).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("workspace").join("stray"), b"x").unwrap();
        let registry = IdentityRegistry::new(&root.join("identities"), 200000..200001, unsafe {
            (libc::getuid(), libc::getgid())
        })
        .expect("registry");
        let error = require_only_reserved(&root, &registry).expect_err("stray entry");
        assert!(error.to_string().contains("stray"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A launcher that stops answering is not waited for forever: the reply
    /// read gives up at its deadline.
    #[test]
    fn the_reply_read_stops_at_its_deadline() {
        let (read, write) = make_pipe().unwrap();
        let writer = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => {
                    libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                    let _ = write_all(write, b"status=ok\n");
                    loop {
                        libc::pause();
                    }
                }
                pid => pid,
            }
        };
        close_fds(&[write]);
        let started = Instant::now();
        let error = read_until(read, Instant::now() + Duration::from_millis(200))
            .expect_err("a silent writer must hit the deadline");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        unsafe {
            libc::kill(writer, libc::SIGKILL);
        }
        // The writer is reaped; it did not exit on its own.
        assert_ne!(wait_bounded(writer, Duration::from_secs(5)), Ok(0));
        close_fds(&[read]);
    }

    /// Directories above the sandbox must be real, owned by root or the
    /// launcher, and not writable by others unless they are sticky.
    #[test]
    fn sandbox_ancestors_must_be_private_or_sticky_directories() {
        let base = temp_dir("ancestors");
        let private = base.join("a").join("b");
        fs::create_dir_all(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).unwrap();
        validate_ancestors(&private).expect("private ancestors are accepted");

        let open = base.join("open");
        fs::create_dir_all(open.join("state")).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let error = validate_ancestors(&open.join("state"))
            .expect_err("a directory writable by others is refused");
        assert!(error.to_string().contains("sticky"), "{error}");

        let sticky = base.join("sticky");
        fs::create_dir_all(sticky.join("state")).unwrap();
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).unwrap();
        validate_ancestors(&sticky.join("state")).expect("sticky directories are accepted");

        let link = base.join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let error = validate_ancestors(&link).expect_err("a symbolic link is refused");
        assert!(error.to_string().contains("real directory"), "{error}");
        assert!(
            error.to_string().contains("link"),
            "the link itself must be named: {error}"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    /// The checkout stream reproduces files, modes, directories and links.
    #[test]
    fn the_checkout_stream_round_trips_a_checkout() {
        use std::os::unix::ffi::OsStrExt;

        let base = temp_dir("checkout-send");
        let source = base.join("source");
        fs::create_dir_all(source.join("src/deep")).unwrap();
        fs::write(source.join("README.md"), b"checkout-readme\n").unwrap();
        fs::set_permissions(source.join("README.md"), fs::Permissions::from_mode(0o640)).unwrap();
        let nested = Path::new("src/deep").join(std::ffi::OsStr::from_bytes(b"script-\xff"));
        let content = b"#!/bin/sh\ntrue\n".repeat(16 * 1024);
        fs::write(source.join(&nested), &content).unwrap();
        fs::set_permissions(source.join(&nested), fs::Permissions::from_mode(0o751)).unwrap();
        // A checkout directory that its owner may not write to: the copy must
        // not inherit that restriction, or it could not receive its children.
        fs::set_permissions(source.join("src"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(source.join("src/deep"), fs::Permissions::from_mode(0o750)).unwrap();
        let target = Path::new("../deep").join(nested.file_name().unwrap());
        std::os::unix::fs::symlink(&target, source.join("src/deep/link")).unwrap();
        let destination = temp_dir("checkout-receive");
        // The checkout's ancestors need search permission, not read permission.
        fs::set_permissions(&base, fs::Permissions::from_mode(0o100)).unwrap();
        let (read, write) = make_pipe().unwrap();
        let sender = start_checkout_sender(&source, write, read).expect("start sender");
        close_fds(&[write]);
        let received = receive_checkout(&mut RawFdIo(read), &destination);
        close_fds(&[read]);
        let sent = wait_bounded(sender, HELPER_TIMEOUT);
        // Restore owner write permission so non-root test runs can remove the fixture.
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(source.join("src"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(sent, Ok(0), "the sender finished cleanly");
        received.expect("the checkout was received");
        assert_eq!(
            fs::read_to_string(destination.join("README.md")).unwrap(),
            "checkout-readme\n"
        );
        // The copy is the run's own and must be writable by it.
        assert_eq!(
            fs::symlink_metadata(destination.join("src"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(destination.join("README.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(fs::read(destination.join(&nested)).unwrap(), content);
        assert_eq!(
            fs::metadata(destination.join("src/deep")).unwrap().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(destination.join(&nested)).unwrap().mode() & 0o777,
            0o751
        );
        assert_eq!(
            fs::read_link(destination.join("src/deep/link")).unwrap(),
            target
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&destination).unwrap();
    }

    /// Existing links to files, directories and absent entries travel as data.
    #[test]
    fn the_checkout_sender_never_follows_links_while_reading() {
        let source = temp_dir("checkout-nofollow");
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("note"), b"a fixture file\n").unwrap();
        let target = "missing/".repeat(32); // exactly fills the initial readlinkat buffer
        std::os::unix::fs::symlink(&target, source.join("link")).unwrap();
        std::os::unix::fs::symlink("../dir", source.join("dir/link-dir")).unwrap();
        std::os::unix::fs::symlink("../note", source.join("dir/link-file")).unwrap();
        let destination = temp_dir("checkout-nofollow-receive");
        let (read, write) = make_pipe().unwrap();
        let sender = start_checkout_sender(&source, write, read).expect("start sender");
        close_fds(&[write]);
        let received = receive_checkout(&mut RawFdIo(read), &destination);
        close_fds(&[read]);
        let sent = wait_bounded(sender, HELPER_TIMEOUT);
        assert_eq!(sent, Ok(0), "links are legitimate checkout entries");
        received.expect("the checkout was received");
        assert_eq!(
            fs::read_link(destination.join("link")).unwrap(),
            Path::new(&target)
        );
        // Nothing was followed: the received entries are the links themselves.
        assert_eq!(
            fs::read_link(destination.join("dir/link-file")).unwrap(),
            Path::new("../note")
        );
        assert_eq!(
            fs::read_link(destination.join("dir/link-dir")).unwrap(),
            Path::new("../dir")
        );
        fs::remove_dir_all(&source).unwrap();
        fs::remove_dir_all(&destination).unwrap();
    }

    /// A file that shrinks while it is streamed must not pass for a complete
    /// copy: the declared length is exactly what is sent.
    #[test]
    fn a_file_shorter_than_declared_is_refused() {
        struct TruncateOnFirstWrite<'a>(&'a Path, bool);
        impl Write for TruncateOnFirstWrite<'_> {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                if !self.1 {
                    self.1 = true;
                    // The file changes after its length was declared.
                    fs::File::options().write(true).open(self.0)?.set_len(1)?;
                }
                Ok(buffer.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let source = temp_dir("checkout-shrink");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("file"), b"0123456789").unwrap();
        let mut stream = TruncateOnFirstWrite(&source.join("file"), false);
        let sent = send_checkout(&source, &mut stream);
        assert!(sent.is_err(), "a shrunk file must fail the sender");
        fs::remove_dir_all(&source).unwrap();
    }

    /// An entry opened for reading is never a symbolic link and always a
    /// regular file.
    #[test]
    fn checkout_files_are_opened_without_following_links() {
        let source = temp_dir("checkout-openat");
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("real"), b"content").unwrap();
        std::os::unix::fs::symlink("real", source.join("link")).unwrap();
        std::os::unix::fs::symlink("dir", source.join("link-dir")).unwrap();
        let fifo =
            std::ffi::CString::new(source.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::mknodat(libc::AT_FDCWD, fifo.as_ptr(), libc::S_IFIFO | 0o600, 0) },
            0
        );
        let dir = open_checkout_root(&source).expect("open fixture root");
        let file = open_checkout_file(dir.as_fd(), c"real").expect("a regular file opens");
        assert_eq!(file.len, 7);
        for refused in [c"link", c"pipe", c"dir", c"link-dir", c"missing"] {
            assert!(
                open_checkout_file(dir.as_fd(), refused).is_err(),
                "{refused:?} must not open as a regular file"
            );
        }
        fs::remove_dir_all(&source).unwrap();
    }

    /// Configured checkout paths require actual directories at each component.
    #[test]
    fn checkout_root_requires_real_directories() {
        let base = temp_dir("checkout-root");
        fs::create_dir_all(base.join("parent/source")).unwrap();
        std::os::unix::fs::symlink("parent", base.join("alias")).unwrap();
        std::os::unix::fs::symlink("parent/source", base.join("alias-source")).unwrap();
        assert!(open_checkout_root(&base.join("parent/source")).is_ok());
        for refused in ["alias/source", "alias-source", "parent/../parent/source"] {
            assert!(
                open_checkout_root(&base.join(refused)).is_err(),
                "{refused}"
            );
        }
        fs::remove_dir_all(&base).unwrap();
    }

    /// A checkout with a special file is refused, and a stream that ends
    /// early is never treated as complete.
    #[test]
    fn incomplete_or_unsupported_checkouts_are_refused() {
        let source = temp_dir("checkout-special");
        fs::create_dir_all(&source).unwrap();
        let fifo =
            std::ffi::CString::new(source.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::mknodat(libc::AT_FDCWD, fifo.as_ptr(), libc::S_IFIFO | 0o600, 0) },
            0
        );
        let (read, write) = make_pipe().unwrap();
        let sender = start_checkout_sender(&source, write, read).expect("start sender");
        close_fds(&[write]);
        let refused = temp_dir("checkout-refused");
        let received = receive_checkout(&mut RawFdIo(read), &refused);
        let sent = wait_bounded(sender, HELPER_TIMEOUT);
        close_fds(&[read]);
        assert!(received.is_err(), "a special file was accepted");
        assert_ne!(sent, Ok(0), "the sender must report the failure");
        fs::remove_dir_all(&refused).unwrap();

        // Declares a 16-byte file but delivers 4 and ends.
        let destination = temp_dir("checkout-truncated");
        let mut truncated = vec![KIND_FILE];
        truncated.extend_from_slice(&4u32.to_le_bytes());
        truncated.extend_from_slice(b"note");
        truncated.extend_from_slice(&0o644u32.to_le_bytes());
        truncated.extend_from_slice(&16u64.to_le_bytes());
        truncated.extend_from_slice(b"abcd");
        let received = receive_checkout(&mut &truncated[..], &destination);
        assert!(received.is_err(), "a truncated stream was accepted");
        fs::remove_dir_all(&source).unwrap();
        fs::remove_dir_all(&destination).unwrap();
    }

    /// The launcher's reply carries the identity of the run back to the caller.
    #[test]
    fn the_reply_carries_the_run_identity() {
        let outcome = RunOutcome {
            exit_code: 0,
            timed_out: false,
            memory_exceeded: false,
            cpu_exceeded: false,
            logs: "line one\n\nline three\n".to_string(),
            duration_ms: 42,
            identity: Some((200042, 200042)),
        };
        let text = encode_reply(&Ok(outcome.clone()), Some((200042, 200042)));
        assert!(text.contains("\nidentity=200042,200042\n"), "{text}");
        assert_eq!(parse_reply(text.as_bytes()).unwrap(), outcome);

        // Policy validation has no identity; the field says so explicitly.
        let policy = RunOutcome {
            identity: None,
            ..outcome.clone()
        };
        let text = encode_reply(&Ok(policy.clone()), None);
        assert!(text.contains("\nidentity=none\n"), "{text}");
        assert_eq!(parse_reply(text.as_bytes()).unwrap(), policy);

        // An error reply keeps its message.
        let text = encode_reply(
            &Err(SandboxError("the run could not start".to_string())),
            None,
        );
        let error = parse_reply(text.as_bytes()).expect_err("error reply");
        assert!(
            error.to_string().contains("the run could not start"),
            "{error}"
        );
    }

    /// A reason often quotes a path. One with a line break must not split
    /// the header of the reply, or the caller learns "malformed line"
    /// instead of why the run did not start. An empty line in the reason
    /// would end the header early.
    #[test]
    fn an_error_reason_with_a_line_break_stays_on_one_reply_line() {
        for (reason, escaped) in [
            ("refused /a\nb and c\\d", "refused /a\\nb and c\\\\d"),
            ("first\r\nsecond", "first\\r\\nsecond"),
            ("between\n\nlines", "between\\n\\nlines"),
        ] {
            let text = encode_reply(
                &Err(SandboxError(reason.to_string())),
                Some((200042, 200042)),
            );
            let error = parse_reply(text.as_bytes()).expect_err("error reply");
            assert_eq!(
                error.to_string(),
                format!("launcher process failed: {escaped}"),
                "{reason:?}"
            );
        }
    }

    /// A reply that is damaged never passes for a result.
    #[test]
    fn damaged_replies_are_rejected() {
        let good = "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=200042,200042\n\nlogs";
        assert!(parse_reply(good.as_bytes()).is_ok());
        for damaged in [
            "",
            "status=ok\nexit_code=0\n\n",
            "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=200042\n\nlogs",
            "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=200042,abc\n\nlogs",
            "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=,200042\n\nlogs",
            "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\n\nlogs",
            "status=ok\nexit_code=x\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=none\n\nlogs",
            "status=ok\nexit_code=0\ntimed_out=maybe\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=none\n\nlogs",
            "status=ok\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=none\nidentity=none\n\nlogs",
            "status=maybe\nexit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=none\n\nlogs",
            "exit_code=0\ntimed_out=0\nmemory_exceeded=0\ncpu_exceeded=0\nduration_ms=1\nidentity=none\n\nlogs",
        ] {
            assert!(parse_reply(damaged.as_bytes()).is_err(), "accepted {damaged:?}");
        }
    }

    /// Reads a setting back with the local Git, exactly as the run's Git
    /// reads the file. It runs from the run's home, a directory outside any
    /// repository, so the checkout that holds this test does not matter.
    fn git_config(path: &Path, args: &[&str]) -> Vec<u8> {
        let output = std::process::Command::new("git")
            .current_dir(path.parent().unwrap())
            .args(["config", "--file"])
            .arg(path)
            .args(args)
            .output()
            .expect("git is available in PATH");
        assert!(
            output.status.success(),
            "git config {} {}: {}",
            args.join(" "),
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// A run layout whose home holds the provisioned configuration.
    fn provisioned(label: &str) -> (PathBuf, Scratch) {
        let root = temp_dir(label);
        let run = Scratch::under(&root, "200042");
        for dir in run.dirs() {
            fs::create_dir_all(dir).unwrap();
        }
        provision_git_config(&run).expect("provision the run's Git configuration");
        (root, run)
    }

    /// The workspace's physical path: what the provisioned entry must hold.
    fn workspace_path(run: &Scratch) -> Vec<u8> {
        fs::canonicalize(&run.workspace)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()
    }

    /// The run's Git names its workspace, exactly once, in a form the local
    /// Git reads back byte for byte. Nothing else is configured.
    #[test]
    fn the_runs_git_configuration_trusts_exactly_its_workspace() {
        let (root, run) = provisioned("git-config");
        let path = run.home.join(".gitconfig");
        assert_eq!(
            git_config(&path, &["--get-all", "safe.directory"]),
            [workspace_path(&run), b"\n".to_vec()].concat()
        );
        assert_eq!(
            git_config(&path, &["--list", "--name-only"]),
            b"safe.directory\n"
        );
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_file(), "a regular file, not a link");
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        // Only the home received anything.
        assert!(fs::read_dir(&run.workspace).unwrap().next().is_none());
        assert!(fs::read_dir(&run.tmp).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    /// A workspace path is data. Whatever it contains, Git reads back the
    /// same path. Nothing is provisioned for a path with a control
    /// character, which cannot be written, or for one ending in `*`, which
    /// Git may take as a pattern for everything below it.
    #[test]
    fn git_configuration_values_survive_git_quoting() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let base = temp_dir("git-config-quoting");
        let mut names: Vec<OsString> = [
            "with space",
            "quote\"and\\backslash",
            "#leading;comment",
            "~tilde",
            "%(prefix)/etc",
            "ünïcødé",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        names.push(OsString::from_vec(b"invalid-\xff".to_vec()));
        for name in &names {
            let label = name.to_string_lossy().into_owned();
            // `Scratch::under` takes a run name as text; these need not be.
            let run = Scratch {
                workspace: base.join("workspace").join(name),
                home: base.join("ci-home").join(name),
                tmp: base.join("tmp").join(name),
            };
            for dir in run.dirs() {
                fs::create_dir_all(dir).unwrap();
            }
            provision_git_config(&run).expect("provision");
            assert_eq!(
                git_config(
                    &run.home.join(".gitconfig"),
                    &["--get-all", "safe.directory"]
                ),
                [workspace_path(&run), b"\n".to_vec()].concat(),
                "{label:?}"
            );
        }
        for (label, reason) in [
            ("line\nbreak\ttab", "control character"),
            ("200042*", "Git pattern"),
            ("*", "Git pattern"),
        ] {
            let refused = Scratch::under(&base, label);
            for dir in refused.dirs() {
                fs::create_dir_all(dir).unwrap();
            }
            let error = provision_git_config(&refused).expect_err("a path that is refused");
            assert!(error.to_string().contains(reason), "{label:?}: {error}");
            assert!(
                !refused.home.join(".gitconfig").try_exists().unwrap(),
                "{label:?}: a refused path left a file behind"
            );
        }
        fs::remove_dir_all(base).unwrap();
    }

    /// The configuration belongs to one run and is never replaced: an entry
    /// already in the run's home, even a link, stops the launch untouched.
    #[test]
    fn git_configuration_is_never_replaced() {
        let (root, run) = provisioned("git-config-existing");
        let path = run.home.join(".gitconfig");
        let first = fs::read(&path).unwrap();
        assert!(
            provision_git_config(&run).is_err(),
            "the same run was provisioned twice"
        );
        assert_eq!(fs::read(&path).unwrap(), first, "the first file changed");

        fs::remove_file(&path).unwrap();
        let other = temp_dir("git-config-decoy");
        let decoy = other.join("decoy");
        fs::write(&decoy, b"[safe]\n\tdirectory = *\n").unwrap();
        std::os::unix::fs::symlink(&decoy, &path).unwrap();
        assert!(
            provision_git_config(&run).is_err(),
            "a link in place of the file was accepted"
        );
        assert_eq!(fs::read(&decoy).unwrap(), b"[safe]\n\tdirectory = *\n");
        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(other).unwrap();
    }

    /// The launcher's umask must not decide whether the run can read the
    /// entry: under a unique identity the run is neither its owner nor in
    /// its group. The umask belongs to the whole process, so it is changed
    /// in a child, as a launcher with another umask would be another process.
    #[test]
    fn git_configuration_stays_readable_whatever_the_umask() {
        let root = temp_dir("git-config-umask");
        let run = Scratch::under(&root, "200042");
        for dir in run.dirs() {
            fs::create_dir_all(dir).unwrap();
        }
        let verdict = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => {
                    libc::umask(0o777);
                    libc::_exit(i32::from(provision_git_config(&run).is_err()))
                }
                pid => pid,
            }
        };
        assert_eq!(
            wait_bounded(verdict, HELPER_TIMEOUT),
            Ok(0),
            "provision under a umask of 0777"
        );
        assert_eq!(
            fs::symlink_metadata(run.home.join(".gitconfig"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        fs::remove_dir_all(root).unwrap();
    }
}
