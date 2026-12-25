use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::cgroup::{CgroupGuard, CgroupLimits};
use crate::util::random_hex;

pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_MEMORY_MB: u64 = 2048;
pub const DEFAULT_CPU_SECS: u64 = 300;
pub const DEFAULT_MAX_PROCESSES: u64 = 256;
pub const DEFAULT_MAX_FILE_MB: u64 = 256;
pub const DEFAULT_MAX_FILES: u64 = 1024;
pub const DEFAULT_MAX_DISK_MB: u64 = 1024;
pub const DEFAULT_MAX_DISK_FILES: u64 = 32768;
/// Minimum tmpfs size for the sandbox rootfs (the rest comes from read-only mounts).
const ROOT_TMPFS_BYTES: u64 = 16 * 1024 * 1024;
const ROOT_TMPFS_INODES: u64 = 128;
const DEV_TMPFS_BYTES: u64 = 1024 * 1024;
const DEV_TMPFS_INODES: u64 = 64;
/// UID used to run bubblewrap when the orchestrator runs as root
/// in the container (root without CAP_SETUID cannot create a user namespace, and the
/// child does not need privileges: the root parent places it in the cgroup).
const BWRAP_DROP_UID: u32 = 10001;
const BWRAP_DROP_GID: u32 = 10001;
/// Headroom for transient UID/bubblewrap startup threads. The exact
/// process limit is applied inside the user namespace by the wrapper.
const NPROC_STARTUP_HEADROOM: u64 = 128;
pub const MAX_LOG_BYTES: usize = 256 * 1024;
/// Never pass operator secrets/environment to CI.
pub const SAFE_ENV_KEYS: [&str; 4] = ["PATH", "LANG", "LC_ALL", "TERM"];

#[derive(Debug, Clone)]
pub struct CIError(pub String);

impl fmt::Display for CIError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CIError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confinement {
    /// Production: requires bubblewrap with namespaces, no network, and no access to
    /// control plane volumes/secrets. Fails closed if unavailable.
    Bubblewrap,
    /// Only for trusted tests/local tools. Never used by the
    /// MCP server or the automatic CI runner.
    UnconfinedForTests,
}

#[derive(Debug, Clone, Copy)]
struct ResourceLimits {
    memory_mb: u64,
    cpu_secs: u64,
    max_processes: u64,
    max_file_mb: u64,
    max_files: u64,
    max_disk_mb: u64,
    max_disk_files: u64,
}

#[derive(Debug, Clone, Copy)]
struct DiskQuotas {
    work_bytes: u64,
    home_bytes: u64,
    tmp_bytes: u64,
    work_inodes: u64,
    home_inodes: u64,
    tmp_inodes: u64,
}

impl DiskQuotas {
    fn from_limits(limits: &ResourceLimits) -> Self {
        // The total writable space of the sandbox (minimal rootfs + /dev + /workspace +
        // /ci-home + /tmp) fits entirely within max_disk_mb. The rootfs and /dev are
        // fixed tmpfs mounts used by the wrapper; the rest is divided among the
        // CI directories.
        let total_bytes = limits.max_disk_mb.saturating_mul(1024 * 1024);
        let fixed_bytes = ROOT_TMPFS_BYTES + DEV_TMPFS_BYTES;
        let remaining_bytes = total_bytes.saturating_sub(fixed_bytes).max(3);
        let work_bytes = remaining_bytes.saturating_mul(3) / 4;
        let rest_bytes = remaining_bytes.saturating_sub(work_bytes);
        let home_bytes = rest_bytes / 2;
        let tmp_bytes = rest_bytes.saturating_sub(home_bytes);
        // The minimal rootfs and /dev are also tmpfs; the total inodes of the
        // writable CI directories is limited to max_disk_files.
        let fixed_inodes = ROOT_TMPFS_INODES + DEV_TMPFS_INODES;
        let remaining = limits.max_disk_files.saturating_sub(fixed_inodes).max(3);
        let work_inodes = remaining.saturating_mul(3) / 4;
        let rest = remaining.saturating_sub(work_inodes);
        let home_inodes = rest / 2;
        let tmp_inodes = rest.saturating_sub(home_inodes);
        Self {
            work_bytes,
            home_bytes,
            tmp_bytes,
            work_inodes,
            home_inodes,
            tmp_inodes,
        }
    }
}

impl ResourceLimits {
    fn from_config(ci_config: &Value) -> Result<Self, CIError> {
        let obj = ci_config.as_object();
        let get = |key: &str, default: u64, min: u64| -> Result<u64, CIError> {
            let Some(obj) = obj else {
                return Ok(default);
            };
            let Some(value) = obj.get(key) else {
                return Ok(default);
            };
            let Some(n) = value.as_u64() else {
                return Err(CIError(format!(
                    "ci_config.{key} must be a positive integer"
                )));
            };
            if n < min {
                return Err(CIError(format!(
                    "ci_config.{key} must be >= {min} (got {n})"
                )));
            }
            Ok(n)
        };
        Ok(Self {
            memory_mb: get("memory_mb", DEFAULT_MEMORY_MB, 32)?,
            cpu_secs: get("cpu_secs", DEFAULT_CPU_SECS, 1)?,
            max_processes: get("max_processes", DEFAULT_MAX_PROCESSES, 4)?,
            max_file_mb: get("max_file_mb", DEFAULT_MAX_FILE_MB, 1)?,
            max_files: get("max_files", DEFAULT_MAX_FILES, 16)?,
            max_disk_mb: get("max_disk_mb", DEFAULT_MAX_DISK_MB, 32)?,
            max_disk_files: get("max_disk_files", DEFAULT_MAX_DISK_FILES, 512)?,
        })
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_symlink() {
            let target = fs::read_link(&from)?;
            std::os::unix::fs::symlink(target, &to)?;
        } else if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn command_from_config(ci_config: &Value) -> Result<Option<Vec<String>>, CIError> {
    let Some(obj) = ci_config.as_object() else {
        return Ok(None);
    };
    let raw = obj.get("cmd").or_else(|| obj.get("command"));
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    if let Some(text) = raw.as_str() {
        return Ok(Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            text.to_string(),
        ]));
    }
    if let Some(items) = raw.as_array() {
        let mut command = Vec::with_capacity(items.len());
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(CIError(
                    "ci_config.cmd must be a string or a list of strings".into(),
                ));
            };
            command.push(text.to_string());
        }
        if command.is_empty() {
            return Err(CIError("ci_config.cmd cannot be an empty list".into()));
        }
        return Ok(Some(command));
    }
    Err(CIError(
        "ci_config.cmd must be a string or a list of strings".into(),
    ))
}

pub(crate) fn truncate_tail(logs: String) -> String {
    if logs.len() <= MAX_LOG_BYTES {
        return logs;
    }
    let mut start = logs.len() - MAX_LOG_BYTES;
    while start < logs.len() && !logs.is_char_boundary(start) {
        start += 1;
    }
    logs[start..].to_string()
}

pub(crate) fn append_bounded(buf: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    if data.len() >= MAX_LOG_BYTES {
        buf.clear();
        buf.extend_from_slice(&data[data.len() - MAX_LOG_BYTES..]);
        return;
    }
    buf.extend_from_slice(data);
    if buf.len() > MAX_LOG_BYTES {
        let excess = buf.len() - MAX_LOG_BYTES;
        buf.drain(..excess);
    }
}

/// Runs CI in a disposable copy of the checkout with a sanitized environment,
/// bubblewrap isolation (namespaces without network, read-only rootfs, no host
/// /data, /home, /root, /run, or /proc) and strict per-execution limits:
/// dedicated cgroup v2 (`memory.max`, `memory.swap.max=0`, `memory.oom.group=1`,
/// `pids.max`, `cpu.max` + aggregate CPU budget), per-process RLIMITs, and
/// tmpfs with total byte/inode quotas for /workspace, /ci-home, and /tmp.
/// Fails closed if bubblewrap or a delegated cgroup is unavailable.
pub fn run_ci(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    run_ci_with(
        checkout_path,
        ci_config,
        timeout_secs,
        extra_env,
        Confinement::Bubblewrap,
    )
}

/// Variant without bubblewrap, only for command mechanics tests.
/// Never use for untrusted code or in the MCP server.
#[doc(hidden)]
pub fn run_ci_unconfined_for_tests(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    run_ci_with(
        checkout_path,
        ci_config,
        timeout_secs,
        extra_env,
        Confinement::UnconfinedForTests,
    )
}

fn run_ci_with(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
    confinement: Confinement,
) -> Result<Value, CIError> {
    let source = Path::new(checkout_path);
    if !source.is_dir() {
        return Err(CIError(format!(
            "checkout does not exist: {}",
            source.display()
        )));
    }
    let Some(command) = command_from_config(ci_config)? else {
        return Ok(json!({
            "status": "pass",
            "exit_code": 0,
            "timed_out": false,
            "logs": "ci_config has no command; nothing to run",
            "duration_ms": 0,
        }));
    };
    let limits = ResourceLimits::from_config(ci_config)?;
    let timeout = timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let temp_root = std::env::temp_dir().join(format!(
        "orchestrator-ci-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    let result = run_ci_inner(
        source,
        &command,
        &temp_root,
        timeout,
        limits,
        extra_env,
        confinement,
    );
    let _ = fs::remove_dir_all(&temp_root);
    result
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn kill_process_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn target_ci_uid() -> u32 {
    if unsafe { libc::geteuid() } == 0 {
        BWRAP_DROP_UID
    } else {
        unsafe { libc::getuid() }
    }
}

pub(crate) fn count_uid_tasks(uid: u32) -> u64 {
    let mut count = 0u64;
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path();
        let Ok(status) = fs::read_to_string(path.join("status")) else {
            continue;
        };
        let mut same_uid = false;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                same_uid = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    == Some(uid);
                break;
            }
        }
        if same_uid {
            let tasks = fs::read_dir(path.join("task"))
                .map(|dir| dir.count() as u64)
                .unwrap_or(1)
                .max(1);
            count = count.saturating_add(tasks);
        }
    }
    count
}

fn set_rlimit(resource: libc::__rlimit_resource_t, soft: u64, hard: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn apply_resource_limits(limits: ResourceLimits, nproc_limit: u64) -> io::Result<()> {
    let memory_bytes = limits.memory_mb.saturating_mul(1024 * 1024);
    set_rlimit(libc::RLIMIT_CORE, 0, 0)?;
    set_rlimit(libc::RLIMIT_AS, memory_bytes, memory_bytes)?;
    set_rlimit(
        libc::RLIMIT_CPU,
        limits.cpu_secs,
        limits.cpu_secs.saturating_add(1),
    )?;
    set_rlimit(libc::RLIMIT_NPROC, nproc_limit, nproc_limit)?;
    let file_bytes = limits.max_file_mb.saturating_mul(1024 * 1024);
    set_rlimit(libc::RLIMIT_FSIZE, file_bytes, file_bytes)?;
    set_rlimit(libc::RLIMIT_NOFILE, limits.max_files, limits.max_files)?;
    Ok(())
}

fn read_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let mut fields = stat[after_comm + 1..].split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

fn read_rss_kb(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Sums the RSS of all descendants of the root process (the sandbox tree
/// in the outer namespace), which limits aggregate consumption even without a cgroup.
fn process_tree_rss_kb(root_pid: u32) -> u64 {
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if let Some(ppid) = read_ppid(pid) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut stack = vec![root_pid];
    let mut seen = HashSet::new();
    let mut rss = 0u64;
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(kb) = read_rss_kb(pid) {
            rss = rss.saturating_add(kb);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    rss
}

struct SpawnedCi {
    child: Child,
    gate_write: Option<RawFd>,
}

fn make_gate_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Keeps the read fd above 10 to avoid colliding with the
    // internal pipes of std::process::Command.
    let hi = unsafe { libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, 10) };
    if hi < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }
    if hi != fds[0] {
        unsafe {
            libc::close(fds[0]);
        }
    }
    Ok((hi, fds[1]))
}

fn close_fd(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

fn release_gate(fd: RawFd) -> io::Result<()> {
    let byte = b"\n";
    let n = unsafe { libc::write(fd, byte.as_ptr() as *const _, 1) };
    let err = if n == 1 {
        None
    } else {
        Some(io::Error::last_os_error())
    };
    close_fd(fd);
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

const GATE_SCRIPT: &str =
    "IFS= read -r _ <&$1 || exit 125; eval \"exec ${1}<&-\"; shift; exec \"$@\"";

fn spawn_confined(
    command: &[String],
    source: &Path,
    work: &Path,
    env: &[(String, String)],
    confinement: Confinement,
    limits: ResourceLimits,
) -> Result<SpawnedCi, CIError> {
    let ci_uid = if confinement == Confinement::Bubblewrap {
        target_ci_uid()
    } else {
        unsafe { libc::getuid() }
    };
    let nproc_limit = count_uid_tasks(ci_uid)
        .saturating_add(limits.max_processes)
        .saturating_add(NPROC_STARTUP_HEADROOM);
    let mut gate_write: Option<RawFd> = None;
    let mut gate_read: Option<RawFd> = None;
    let mut cmd = match confinement {
        Confinement::Bubblewrap => {
            let (read_fd, write_fd) = make_gate_pipe()
                .map_err(|e| CIError(format!("failed to create sandbox gate: {e}")))?;
            gate_read = Some(read_fd);
            gate_write = Some(write_fd);

            let quotas = DiskQuotas::from_limits(&limits);
            let root_bytes = ROOT_TMPFS_BYTES.to_string();
            let dev_bytes = DEV_TMPFS_BYTES.to_string();
            let root_inodes = ROOT_TMPFS_INODES.to_string();
            let dev_inodes = DEV_TMPFS_INODES.to_string();
            let work_bytes = quotas.work_bytes.to_string();
            let home_bytes = quotas.home_bytes.to_string();
            let tmp_bytes = quotas.tmp_bytes.to_string();
            let work_inodes = quotas.work_inodes.to_string();
            let home_inodes = quotas.home_inodes.to_string();
            let tmp_inodes = quotas.tmp_inodes.to_string();

            // The launcher only execs bwrap after the root parent has placed it in the
            // cgroup and released the gate. Thus no CI process runs outside
            // the aggregate cgroup limits.
            let mut bwrap = Command::new("bwrap");
            bwrap.args([
                "--unshare-all",
                "--die-with-parent",
                "--new-session",
                "--uid",
                "0",
                "--gid",
                "0",
                "--cap-drop",
                "ALL",
                "--cap-add",
                "CAP_SYS_ADMIN",
                "--cap-add",
                "CAP_SETPCAP",
                "--size",
            ]);
            bwrap.arg(&root_bytes);
            bwrap.args([
                "--tmpfs",
                "/",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--ro-bind-try",
                "/bin",
                "/bin",
                "--ro-bind-try",
                "/sbin",
                "/sbin",
                "--ro-bind-try",
                "/etc",
                "/etc",
                "--ro-bind-try",
                "/opt",
                "/opt",
                // No /proc: recent kernels refuse to mount procfs in a user
                // namespace inside the container (mount_too_revealing), and exposing
                // the outer /proc would leak control plane processes/mounts.
                "--ro-bind",
            ]);
            bwrap.arg(source);
            bwrap.args(["/ci-src", "--size"]);
            bwrap.arg(&work_bytes);
            bwrap.args(["--tmpfs", "/workspace", "--size"]);
            bwrap.arg(&home_bytes);
            bwrap.args(["--tmpfs", "/ci-home", "--size"]);
            bwrap.arg(&tmp_bytes);
            bwrap.args([
                "--tmpfs",
                "/tmp",
                "--dev",
                "/dev",
                "--chdir",
                "/workspace",
                "--clearenv",
            ]);
            for (key, value) in env {
                bwrap.args(["--setenv", key, value]);
            }
            // The wrapper runs as root in the user namespace with CAP_SYS_ADMIN
            // only to remount the tmpfs with size+nr_inodes and copy the
            // read-only checkout to /workspace. After copying, it applies the
            // exact NPROC and drops ALL capabilities via setpriv before
            // executing CI.
            let script = "\
set -e
mnt() { mount -t tmpfs -o \"remount,size=$1,nr_inodes=$2\" tmpfs \"$3\" || exit 125; }
mnt \"$1\" \"$2\" /
mnt \"$3\" \"$4\" /dev
mnt \"$5\" \"$6\" /tmp
mnt \"$7\" \"$8\" /ci-home
mnt \"$9\" \"${10}\" /workspace
cp -R /ci-src/. /workspace/ || { echo 'failed to copy checkout to CI tmpfs' >&2; exit 125; }
ulimit -S -u \"${11}\" || exit 125
ulimit -H -u \"${11}\" || exit 125
shift 11
exec setpriv --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all -- \"$@\"
";
            let nproc = limits.max_processes.to_string();
            bwrap.arg("--");
            bwrap.arg("/bin/bash");
            bwrap.arg("-c");
            bwrap.arg(script);
            bwrap.arg("sandbox-ci");
            for arg in [
                &root_bytes,
                &root_inodes,
                &dev_bytes,
                &dev_inodes,
                &tmp_bytes,
                &tmp_inodes,
                &home_bytes,
                &home_inodes,
                &work_bytes,
                &work_inodes,
                &nproc,
            ] {
                bwrap.arg(arg);
            }
            bwrap.arg(&command[0]).args(&command[1..]);
            bwrap.env_clear();
            bwrap.env("PATH", "/usr/local/bin:/usr/bin:/bin");

            let gate_arg = read_fd.to_string();
            let mut launcher = Command::new("/bin/bash");
            launcher
                .args(["-c", GATE_SCRIPT, "ci-gate", &gate_arg])
                .arg("bwrap")
                .args(bwrap.get_args());
            launcher.env_clear();
            launcher.env("PATH", "/usr/local/bin:/usr/bin:/bin");
            launcher
        }
        Confinement::UnconfinedForTests => {
            let mut cmd = Command::new(&command[0]);
            cmd.args(&command[1..])
                .current_dir(work)
                .env_clear()
                .envs(env.iter().cloned());
            cmd
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let drop_privileges = confinement == Confinement::Bubblewrap && unsafe { libc::geteuid() } == 0;
    unsafe {
        cmd.pre_exec(move || {
            // New group/session to also kill descendants on timeout.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = gate_read {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            apply_resource_limits(limits, nproc_limit)?;
            if drop_privileges {
                // Root in the container cannot create a user namespace;
                // bubblewrap runs as an unprivileged user and the root parent
                // handles the cgroup.
                if libc::setgroups(0, std::ptr::null()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setgid(BWRAP_DROP_GID) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(BWRAP_DROP_UID) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(child) => {
            if let Some(fd) = gate_read {
                close_fd(fd);
            }
            Ok(SpawnedCi { child, gate_write })
        }
        Err(e) => {
            if let Some(fd) = gate_read {
                close_fd(fd);
            }
            if let Some(fd) = gate_write {
                close_fd(fd);
            }
            Err(match confinement {
                Confinement::Bubblewrap => CIError(format!(
                    "failed to start bubblewrap sandbox (CI requires isolation): {e}"
                )),
                Confinement::UnconfinedForTests => CIError(format!("failed to run CI: {e}")),
            })
        }
    }
}

pub(crate) struct PipeSlot {
    pub(crate) fd: RawFd,
    pub(crate) closed: bool,
    pub(crate) buf: Vec<u8>,
}

impl PipeSlot {
    pub(crate) fn new(fd: RawFd) -> Result<Self, CIError> {
        set_nonblocking(fd).map_err(|e| CIError(format!("failed to configure CI pipe: {e}")))?;
        Ok(Self {
            fd,
            closed: false,
            buf: Vec::new(),
        })
    }

    fn drain(&mut self) {
        if self.closed {
            return;
        }
        let mut chunk = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(self.fd, chunk.as_mut_ptr() as *mut _, chunk.len()) };
            if n > 0 {
                append_bounded(&mut self.buf, &chunk[..n as usize]);
            } else if n == 0 {
                self.closed = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EAGAIN)
                {
                    break;
                }
                self.closed = true;
                break;
            }
        }
    }
}

pub(crate) fn poll_pipes(slots: &mut [&mut PipeSlot], timeout_ms: i32) {
    let mut fds: Vec<libc::pollfd> = slots
        .iter()
        .filter(|slot| !slot.closed)
        .map(|slot| libc::pollfd {
            fd: slot.fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        })
        .collect();
    if fds.is_empty() {
        if timeout_ms > 0 {
            std::thread::sleep(Duration::from_millis(timeout_ms as u64));
        }
        return;
    }
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if rc > 0 {
        for slot in slots.iter_mut() {
            if !slot.closed {
                slot.drain();
            }
        }
    }
}

fn run_ci_inner(
    source: &Path,
    command: &[String],
    temp_root: &Path,
    timeout: u64,
    limits: ResourceLimits,
    extra_env: Option<&HashMap<String, String>>,
    confinement: Confinement,
) -> Result<Value, CIError> {
    let bubblewrap = confinement == Confinement::Bubblewrap;
    let mut cgroup = if bubblewrap {
        Some(
            CgroupGuard::create(&CgroupLimits {
                memory_mb: limits.memory_mb,
                max_processes: limits.max_processes,
            })
            .map_err(|e| CIError(format!("CI requires a delegated cgroup v2: {e}")))?,
        )
    } else {
        None
    };

    let (work, home, tmp) = if bubblewrap {
        // Nothing is copied/written to the host filesystem: the source checkout is
        // mounted read-only at /ci-src and copied to a quota-limited tmpfs inside
        // the sandbox.
        (source.to_path_buf(), PathBuf::new(), PathBuf::new())
    } else {
        let work = temp_root.join("workspace");
        let home = temp_root.join("home");
        let tmp = temp_root.join("tmp");
        fs::create_dir_all(&home)
            .and_then(|_| fs::create_dir_all(&tmp))
            .map_err(|e| CIError(format!("failed to prepare CI temp dir: {e}")))?;
        // Path without bubblewrap is only for trusted mechanics tests.
        copy_tree(source, &work)
            .map_err(|e| CIError(format!("failed to copy checkout to CI: {e}")))?;
        (work, home, tmp)
    };

    let mut env: Vec<(String, String)> = Vec::new();
    for key in SAFE_ENV_KEYS {
        if let Ok(val) = std::env::var(key) {
            if !val.is_empty() {
                env.push((key.to_string(), val));
            }
        }
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
    }
    let home_dir = match confinement {
        Confinement::Bubblewrap => "/ci-home".to_string(),
        Confinement::UnconfinedForTests => home.to_string_lossy().to_string(),
    };
    let tmp_dir = match confinement {
        Confinement::Bubblewrap => "/tmp".to_string(),
        Confinement::UnconfinedForTests => tmp.to_string_lossy().to_string(),
    };
    env.push(("HOME".into(), home_dir));
    env.push(("TMPDIR".into(), tmp_dir));
    if let Some(extra) = extra_env {
        for (key, value) in extra {
            if key.starts_with("CI_") || key == "PROJECT_ID" {
                env.push((key.clone(), value.clone()));
            }
        }
    }

    let started = Instant::now();
    let SpawnedCi {
        mut child,
        mut gate_write,
    } = spawn_confined(command, source, &work, &env, confinement, limits)?;
    let child_pid = child.id();

    if let Some(cg) = &cgroup {
        if let Err(e) = cg.add_pid(child_pid) {
            if let Some(fd) = gate_write.take() {
                close_fd(fd);
            }
            kill_process_group(child_pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(CIError(format!("failed to place CI in cgroup: {e}")));
        }
    }

    let setup = (|| -> Result<(PipeSlot, PipeSlot, std::process::ChildStdout, std::process::ChildStderr), CIError> {
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| CIError("CI stdout unavailable".into()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| CIError("CI stderr unavailable".into()))?;
        let out_slot = PipeSlot::new(stdout_pipe.as_raw_fd())?;
        let err_slot = PipeSlot::new(stderr_pipe.as_raw_fd())?;
        Ok((out_slot, err_slot, stdout_pipe, stderr_pipe))
    })();
    let (mut out_slot, mut err_slot, _stdout_keepalive, _stderr_keepalive) = match setup {
        Ok(v) => v,
        Err(e) => {
            if let Some(fd) = gate_write.take() {
                close_fd(fd);
            }
            if let Some(cg) = &cgroup {
                cg.kill_all();
            }
            kill_process_group(child_pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };

    if let Some(fd) = gate_write.take() {
        if let Err(e) = release_gate(fd) {
            if let Some(cg) = &cgroup {
                cg.kill_all();
            }
            kill_process_group(child_pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(CIError(format!("failed to release CI sandbox: {e}")));
        }
    }

    let mut timed_out = false;
    let mut memory_exceeded = false;
    let mut cpu_exceeded = false;
    let mut exit_code = 0;
    let mut child_exited = false;
    let mut drain_deadline: Option<Instant> = None;
    let limit = Duration::from_secs(timeout);
    let memory_limit_kb = limits.memory_mb.saturating_mul(1024);
    let cpu_limit_usec = limits.cpu_secs.saturating_mul(1_000_000);
    let mut last_memory_check = started;
    let mut last_cpu_check = started;
    loop {
        if !child_exited {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code().unwrap_or(-1);
                    child_exited = true;
                    // Terminate descendants that remained in the group/cgroup.
                    kill_process_group(child_pid);
                    if let Some(cg) = &cgroup {
                        cg.kill_all();
                        let ev = cg.memory_events();
                        if ev.oom_kill > 0 || ev.oom_group_kill > 0 {
                            memory_exceeded = true;
                            if exit_code == 0 || exit_code == -1 {
                                exit_code = 137;
                            }
                        }
                    }
                    drain_deadline = Some(Instant::now() + Duration::from_millis(300));
                }
                Ok(None) => {
                    let now = Instant::now();
                    let elapsed = now.duration_since(started);
                    if elapsed >= limit {
                        timed_out = true;
                        exit_code = 124;
                        child_exited = true;
                        kill_process_group(child_pid);
                        if let Some(cg) = &cgroup {
                            cg.kill_all();
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        drain_deadline = Some(now + Duration::from_millis(300));
                    } else if let Some(cg) = &cgroup {
                        if now.duration_since(last_cpu_check) >= Duration::from_millis(10) {
                            last_cpu_check = now;
                            let ev = cg.memory_events();
                            let mem_hit = ev.oom_kill > 0 || ev.oom_group_kill > 0;
                            let cpu_hit = cg.cpu_usage_usec().unwrap_or(0) >= cpu_limit_usec;
                            if mem_hit || cpu_hit {
                                if mem_hit {
                                    memory_exceeded = true;
                                }
                                if cpu_hit {
                                    cpu_exceeded = true;
                                }
                                exit_code = 137;
                                child_exited = true;
                                kill_process_group(child_pid);
                                cg.kill_all();
                                let _ = child.kill();
                                let _ = child.wait();
                                drain_deadline = Some(now + Duration::from_millis(300));
                            }
                        }
                        if !child_exited {
                            poll_pipes(&mut [&mut out_slot, &mut err_slot], 10);
                        }
                    } else {
                        if now.duration_since(last_memory_check) >= Duration::from_millis(50) {
                            last_memory_check = now;
                            if process_tree_rss_kb(child_pid) > memory_limit_kb {
                                memory_exceeded = true;
                                exit_code = 137;
                                child_exited = true;
                                kill_process_group(child_pid);
                                let _ = child.kill();
                                let _ = child.wait();
                                drain_deadline = Some(now + Duration::from_millis(300));
                            }
                        }
                        if !child_exited {
                            let remaining = (limit - elapsed).as_millis().min(20) as i32;
                            poll_pipes(&mut [&mut out_slot, &mut err_slot], remaining.max(1));
                        }
                    }
                }
                Err(e) => {
                    if let Some(cg) = &cgroup {
                        cg.kill_all();
                    }
                    kill_process_group(child_pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CIError(format!("failed to wait for CI: {e}")));
                }
            }
        }
        if child_exited {
            if out_slot.closed && err_slot.closed {
                break;
            }
            let deadline = drain_deadline.unwrap_or_else(Instant::now);
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = (deadline - now).as_millis().min(20) as i32;
            poll_pipes(&mut [&mut out_slot, &mut err_slot], wait.max(1));
            if out_slot.closed && err_slot.closed {
                break;
            }
        }
    }
    // Ensure no descendant survives even on drain error.
    kill_process_group(child_pid);
    if let Some(cg) = &cgroup {
        cg.kill_all();
    }
    let _ = child.kill();
    let _ = child.wait();

    if let Some(cg) = &cgroup {
        let ev = cg.memory_events();
        if ev.oom_kill > 0 || ev.oom_group_kill > 0 {
            memory_exceeded = true;
            if exit_code == 0 || exit_code == -1 {
                exit_code = 137;
            }
        }
        if cg.cpu_usage_usec().unwrap_or(0) > cpu_limit_usec {
            cpu_exceeded = true;
            if exit_code == 0 {
                exit_code = 137;
            }
        }
    }

    let mut logs = String::from_utf8_lossy(&out_slot.buf).into_owned();
    logs.push_str(&String::from_utf8_lossy(&err_slot.buf));
    if timed_out {
        logs.push_str(&format!("\nTIMEOUT after {timeout}s"));
    }
    if memory_exceeded {
        logs.push_str(&format!(
            "\nRESOURCE LIMIT EXCEEDED (memory > {} MB); sandbox terminated",
            limits.memory_mb
        ));
    }
    if cpu_exceeded {
        logs.push_str(&format!(
            "\nRESOURCE LIMIT EXCEEDED (cpu > {}s); sandbox terminated",
            limits.cpu_secs
        ));
    }
    if let Some(cg) = cgroup.as_mut() {
        if let Err(e) = cg.cleanup() {
            logs.push_str(&format!("\n[cgroup cleanup: {e}]"));
        }
    }
    let logs = truncate_tail(logs);
    let status = if exit_code == 0 && !timed_out && !memory_exceeded && !cpu_exceeded {
        "pass"
    } else {
        "fail"
    };
    Ok(json!({
        "status": status,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "memory_exceeded": memory_exceeded,
        "cpu_exceeded": cpu_exceeded,
        "logs": logs,
        "duration_ms": started.elapsed().as_millis() as i64,
        "limits": {
            "memory_mb": limits.memory_mb,
            "cpu_secs": limits.cpu_secs,
            "max_processes": limits.max_processes,
            "max_file_mb": limits.max_file_mb,
            "max_files": limits.max_files,
            "max_disk_mb": limits.max_disk_mb,
            "max_disk_files": limits.max_disk_files,
        },
    }))
}
