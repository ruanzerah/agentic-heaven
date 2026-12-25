//! Access to the delegated cgroup v2 for CI.
//!
//! CI never runs only with per-process limits (RLIMIT_*), because a
//! process can fork children and distribute memory/CPU/PIDs among them. Each
//! Bubblewrap execution gets its own cgroup v2 with `memory.max`,
//! `memory.swap.max=0`, `memory.oom.group=1`, `pids.max`, and `cpu.max`, and the
//! process is only released to run after entering that cgroup.
//!
//! The delegated root comes from `ORCHESTRATOR_CI_CGROUP_ROOT` (used in the container)
//! or is discovered by walking up the process's own cgroup tree until a
//! writable ancestor is found with the `cpu`, `memory`, and `pids` controllers already
//! enabled for children (the user's systemd session on the host). If there is no
//! delegated cgroup, CI fails closed.

use std::collections::HashSet;
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io;
use std::os::raw::c_char;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::util::random_hex;

pub const CGROUP_ROOT_ENV: &str = "ORCHESTRATOR_CI_CGROUP_ROOT";
pub const CGROUP_RUN_PREFIX: &str = "orchestrator-ci-";
const REQUIRED_CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];
const CGROUP_V2_MOUNT: &str = "/sys/fs/cgroup";

#[derive(Debug, Clone)]
pub struct CgroupError(pub String);

impl fmt::Display for CgroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CgroupError {}

#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryEvents {
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

pub struct CgroupLimits {
    pub memory_mb: u64,
    pub max_processes: u64,
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn write_cgroup_file(path: &Path, value: &str) -> Result<(), CgroupError> {
    fs::write(path, value).map_err(|e| {
        CgroupError(format!(
            "failed to write {} to {}: {e}",
            value,
            path.display()
        ))
    })
}

fn has_controllers(path: &Path, file: &str) -> Result<HashSet<String>, CgroupError> {
    let text = read_trim(&path.join(file)).ok_or_else(|| {
        CgroupError(format!(
            "{} is not a valid cgroup v2 (missing {file} file)",
            path.display()
        ))
    })?;
    Ok(text.split_whitespace().map(|s| s.to_string()).collect())
}

fn missing_controllers(available: &HashSet<String>) -> Vec<&'static str> {
    REQUIRED_CONTROLLERS
        .iter()
        .copied()
        .filter(|c| !available.contains(*c))
        .collect()
}

fn is_writable_dir(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr() as *const c_char, libc::W_OK) == 0 }
}

fn validate_root(path: &Path, enable_controllers: bool) -> Result<(), CgroupError> {
    if !path.is_dir() {
        return Err(CgroupError(format!(
            "delegated cgroup does not exist or is not a directory: {}",
            path.display()
        )));
    }
    if !path.join("cgroup.procs").exists() {
        return Err(CgroupError(format!(
            "{} does not appear to be cgroup v2 (missing cgroup.procs)",
            path.display()
        )));
    }
    if !is_writable_dir(path) {
        return Err(CgroupError(format!(
            "delegated cgroup not writable for uid {}: {}",
            unsafe { libc::geteuid() },
            path.display()
        )));
    }
    let controllers = has_controllers(path, "cgroup.controllers")?;
    let missing = missing_controllers(&controllers);
    if !missing.is_empty() {
        return Err(CgroupError(format!(
            "cgroup {} does not provide required controllers: {}",
            path.display(),
            missing.join(", ")
        )));
    }
    let enabled = has_controllers(path, "cgroup.subtree_control")?;
    let need_enable: Vec<&str> = REQUIRED_CONTROLLERS
        .iter()
        .copied()
        .filter(|c| !enabled.contains(*c))
        .collect();
    if !need_enable.is_empty() {
        if !enable_controllers {
            return Err(CgroupError(format!(
                "cgroup {} does not have {} enabled in cgroup.subtree_control",
                path.display(),
                need_enable.join(", ")
            )));
        }
        let value = need_enable
            .iter()
            .map(|c| format!("+{c}"))
            .collect::<Vec<_>>()
            .join(" ");
        write_cgroup_file(&path.join("cgroup.subtree_control"), &format!("{value}\n"))?;
        let enabled = has_controllers(path, "cgroup.subtree_control")?;
        let still_missing: Vec<&str> = REQUIRED_CONTROLLERS
            .iter()
            .copied()
            .filter(|c| !enabled.contains(*c))
            .collect();
        if !still_missing.is_empty() {
            return Err(CgroupError(format!(
                "could not enable {} in cgroup {}",
                still_missing.join(", "),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Finds the delegated cgroup where CI can create sub-cgroups with
/// cpu/memory/pids. In production in the container, the path is explicit via
/// the environment; on the development host, walks up the current cgroup tree to
/// the systemd session delegated to the user.
pub fn discover_root() -> Result<PathBuf, CgroupError> {
    if let Ok(value) = std::env::var(CGROUP_ROOT_ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            let root = PathBuf::from(trimmed);
            validate_root(&root, true).map_err(|e| {
                CgroupError(format!(
                    "{CGROUP_ROOT_ENV}={} is invalid: {e}",
                    root.display()
                ))
            })?;
            return Ok(root);
        }
    }
    let proc_cgroup = fs::read_to_string("/proc/self/cgroup").map_err(|e| {
        CgroupError(format!(
            "could not read /proc/self/cgroup to discover the CI cgroup: {e}"
        ))
    })?;
    let rel = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| {
            CgroupError("cgroup v2 not detected in /proc/self/cgroup; CI requires v2".into())
        })?;
    let mount = Path::new(CGROUP_V2_MOUNT);
    let mut cur = mount.join(rel.trim_start_matches('/'));
    let mut attempts = Vec::new();
    loop {
        if cur.starts_with(mount) {
            match validate_root(&cur, false) {
                Ok(()) => return Ok(cur),
                Err(e) => attempts.push(format!("{}: {}", cur.display(), e.0)),
            }
        } else {
            break;
        }
        if cur == mount || !cur.pop() {
            break;
        }
    }
    Err(CgroupError(format!(
        "no writable delegated cgroup v2 with cpu/memory/pids found. \
         Set {CGROUP_ROOT_ENV} or run deploy/setup-ci-cgroup.sh. Attempts: {}",
        attempts.join("; ")
    )))
}

pub struct CgroupGuard {
    path: PathBuf,
    cleaned: bool,
}

impl CgroupGuard {
    pub fn create(limits: &CgroupLimits) -> Result<Self, CgroupError> {
        let root = discover_root()?;
        let path = root.join(format!(
            "{CGROUP_RUN_PREFIX}{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir(&path).map_err(|e| {
            CgroupError(format!(
                "failed to create CI cgroup at {}: {e}",
                path.display()
            ))
        })?;
        let guard = Self {
            path,
            cleaned: false,
        };
        let memory_bytes = limits.memory_mb.saturating_mul(1024 * 1024);
        write_cgroup_file(&guard.path.join("memory.max"), &format!("{memory_bytes}\n"))?;
        // No swap: the memory limit is real resident/anonymous pages.
        write_cgroup_file(&guard.path.join("memory.swap.max"), "0\n")?;
        // OOM kills the entire group, never just a random CI child.
        write_cgroup_file(&guard.path.join("memory.oom.group"), "1\n")?;
        write_cgroup_file(
            &guard.path.join("pids.max"),
            &format!("{}\n", limits.max_processes),
        )?;
        // Aggregate bandwidth ceiling of 1 CPU to limit overshoot between
        // cpu.stat reads; the total cpu_secs budget is monitored every
        // 10ms via cpu.stat and also checked after exit.
        write_cgroup_file(&guard.path.join("cpu.max"), "100000 100000\n")?;
        Ok(guard)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn add_pid(&self, pid: u32) -> Result<(), CgroupError> {
        write_cgroup_file(&self.path.join("cgroup.procs"), &format!("{pid}\n"))
    }

    fn read_counter(path: &Path, key: &str) -> Option<u64> {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some(key) {
                return parts.next().and_then(|v| v.parse().ok());
            }
        }
        None
    }

    pub fn cpu_usage_usec(&self) -> Option<u64> {
        Self::read_counter(&self.path.join("cpu.stat"), "usage_usec")
    }

    pub fn memory_events(&self) -> MemoryEvents {
        let path = self.path.join("memory.events");
        MemoryEvents {
            oom_kill: Self::read_counter(&path, "oom_kill").unwrap_or(0),
            oom_group_kill: Self::read_counter(&path, "oom_group_kill").unwrap_or(0),
        }
    }

    pub fn kill_all(&self) {
        let _ = write_cgroup_file(&self.path.join("cgroup.kill"), "1\n");
    }

    fn procs_empty(&self) -> bool {
        read_trim(&self.path.join("cgroup.procs"))
            .map(|s| s.is_empty())
            .unwrap_or(true)
    }

    pub fn cleanup(&mut self) -> Result<(), CgroupError> {
        if self.cleaned {
            return Ok(());
        }
        self.kill_all();
        let start = Instant::now();
        while !self.procs_empty() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut last_err = None;
        for _ in 0..100 {
            match fs::remove_dir(&self.path) {
                Ok(()) => {
                    self.cleaned = true;
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.cleaned = true;
                    return Ok(());
                }
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    last_err = Some(e);
                    self.kill_all();
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(CgroupError(format!(
                        "failed to remove cgroup {}: {e}",
                        self.path.display()
                    )));
                }
            }
        }
        Err(CgroupError(format!(
            "cgroup {} remained busy after kill: {}",
            self.path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "EBUSY".into())
        )))
    }
}

impl Drop for CgroupGuard {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = self.cleanup();
        }
    }
}

/// Lists leftover CI sub-cgroups (e.g., after an orchestrator crash).
/// The caller decides the minimum age before killing/removing, to avoid touching
/// active executions.
pub fn run_cgroups(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(CGROUP_RUN_PREFIX))
                .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}
