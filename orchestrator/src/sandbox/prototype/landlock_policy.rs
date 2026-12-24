//! Landlock filesystem policy for CI processes.
//!
//! Reference: https://docs.kernel.org/userspace-api/landlock.html
//! Crate reference: https://docs.rs/landlock/0.4.8/landlock/
//!
//! The ruleset handles every filesystem access right of ABI 4 (plus
//! `IOCTL_DEV` from ABI 5 when the kernel has it), so it is a complete
//! allowlist: anything without a rule cannot be opened, read, written,
//! executed, listed, created, removed, linked, renamed or truncated. It is
//! built with `HardRequirement`; an unsupported right is an error, never a
//! silent downgrade.
//!
//! Test-only prototype code; not compiled into production builds.

use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use landlock::{
    AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, ABI,
};

use crate::sandbox::probe::required_fs_access;

/// Toolchain directories the sandbox may read and execute.
pub(super) const TOOLCHAIN_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/opt"];
/// Configuration the sandbox may read but not execute.
pub(super) const CONFIG_PATH: &str = "/etc";
/// The only device files the sandbox may open, for reading and writing.
pub(super) const INERT_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];

/// Names of the three parent directories that hold one subdirectory per run.
pub(super) const SCRATCH_PARENTS: [&str; 3] = ["workspace", "ci-home", "tmp"];

/// The directories of one run: a subdirectory named `run` inside each parent
/// directory under `root`. No other local user can create entries there, so
/// nothing can be injected into or left behind in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scratch {
    pub workspace: PathBuf,
    pub home: PathBuf,
    pub tmp: PathBuf,
}

impl Scratch {
    /// The run directories `root/<parent>/<run>`.
    pub(super) fn under(root: &Path, run: &str) -> Self {
        let [workspace, home, tmp] = SCRATCH_PARENTS;
        Self {
            workspace: root.join(workspace).join(run),
            home: root.join(home).join(run),
            tmp: root.join(tmp).join(run),
        }
    }

    /// The parent directories themselves.
    pub(super) fn parents(root: &Path) -> [PathBuf; 3] {
        SCRATCH_PARENTS.map(|parent| root.join(parent))
    }

    pub(super) fn dirs(&self) -> [&Path; 3] {
        [&self.workspace, &self.home, &self.tmp]
    }
}

/// Rights a path rule grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PathRule {
    pub path: PathBuf,
    pub access: BitFlags<AccessFs>,
}

/// Access rights the ruleset handles: everything through ABI 4 and, on
/// kernels that support it, device ioctls.
pub(super) fn handled_access(abi: u32) -> BitFlags<AccessFs> {
    let mut access = required_fs_access();
    if abi >= ABI::V5 as u32 {
        access |= AccessFs::IoctlDev;
    }
    access
}

fn toolchain_access() -> BitFlags<AccessFs> {
    AccessFs::Execute | AccessFs::ReadFile | AccessFs::ReadDir
}

fn config_access() -> BitFlags<AccessFs> {
    AccessFs::ReadFile | AccessFs::ReadDir
}

fn device_access(abi: u32) -> BitFlags<AccessFs> {
    let mut access = AccessFs::ReadFile | AccessFs::WriteFile;
    if abi >= ABI::V5 as u32 {
        access |= AccessFs::IoctlDev;
    }
    access
}

/// Everything a run may do in its scratch area, except creating device
/// nodes and sockets and sending ioctls to device files.
pub(super) fn scratch_access() -> BitFlags<AccessFs> {
    required_fs_access() & !(AccessFs::MakeChar | AccessFs::MakeBlock | AccessFs::MakeSock)
}

/// Computes the rules without touching the filesystem. `exists` decides which
/// optional toolchain paths are present; mandatory paths are checked by the
/// caller.
pub(super) fn planned_rules(
    scratch: &Scratch,
    abi: u32,
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathRule> {
    let mut rules = Vec::new();
    for path in TOOLCHAIN_PATHS {
        if exists(Path::new(path)) {
            rules.push(PathRule {
                path: PathBuf::from(path),
                access: toolchain_access(),
            });
        }
    }
    rules.push(PathRule {
        path: PathBuf::from(CONFIG_PATH),
        access: config_access(),
    });
    for device in INERT_DEVICES {
        if exists(Path::new(device)) {
            rules.push(PathRule {
                path: PathBuf::from(device),
                access: device_access(abi),
            });
        }
    }
    for dir in scratch.dirs() {
        rules.push(PathRule {
            path: dir.to_path_buf(),
            access: scratch_access(),
        });
    }
    rules
}

/// Creates the ruleset with `HardRequirement`. The returned descriptor is
/// never enforced here; the launcher enforces it in the child before `exec`.
pub(super) fn build_ruleset(scratch: &Scratch, abi: u32) -> Result<RulesetCreated, String> {
    if abi < crate::sandbox::probe::REQUIRED_LANDLOCK_ABI {
        return Err(format!(
            "Landlock ABI {abi} is below the required {}",
            crate::sandbox::probe::REQUIRED_LANDLOCK_ABI
        ));
    }
    for dir in scratch.dirs() {
        // A symbolic link in place of a run directory must not become a rule.
        match fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            _ => return Err(format!("run directory is missing: {}", dir.display())),
        }
    }
    for mandatory in ["/usr", CONFIG_PATH]
        .into_iter()
        .chain(INERT_DEVICES.iter().copied())
    {
        if !Path::new(mandatory).exists() {
            return Err(format!("mandatory sandbox path is missing: {mandatory}"));
        }
    }
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(handled_access(abi))
        .map_err(|e| format!("Landlock refused the handled access rights: {e}"))?
        .create()
        .map_err(|e| format!("Landlock refused to create the ruleset: {e}"))?;
    for rule in planned_rules(scratch, abi, |p| p.exists()) {
        let parent = PathFd::new(&rule.path).map_err(|e| {
            format!(
                "cannot open {} for a Landlock rule: {e}",
                rule.path.display()
            )
        })?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(parent, rule.access))
            .map_err(|e| format!("Landlock refused the rule for {}: {e}", rule.path.display()))?;
    }
    Ok(ruleset)
}

/// Enforces the prepared ruleset on the calling thread through its descriptor,
/// exactly as the launcher does, and requires `no_new_privs`. Irreversible;
/// only called in a forked child.
pub(super) fn enforce(ruleset: RulesetCreated) -> Result<(), String> {
    let fd =
        Option::<OwnedFd>::from(ruleset).ok_or_else(|| "ruleset has no descriptor".to_string())?;
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // The ruleset was built with HardRequirement: the kernel enforces all
        // of it or refuses.
        if libc::syscall(
            libc::SYS_landlock_restrict_self,
            fd.as_raw_fd() as libc::c_uint,
            0 as libc::c_uint,
        ) != 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::prototype::test_support::temp_dir;

    fn scratch(root: &Path) -> Scratch {
        Scratch::under(root, "run")
    }

    fn make_run_dirs(root: &Path) -> Scratch {
        let scratch = scratch(root);
        for dir in scratch.dirs() {
            fs::create_dir_all(dir).unwrap();
        }
        scratch
    }

    fn exists_all(_: &Path) -> bool {
        true
    }

    #[test]
    fn handled_access_covers_every_abi_four_right() {
        let abi4 = handled_access(4);
        assert_eq!(abi4, required_fs_access());
        assert!(!abi4.contains(AccessFs::IoctlDev));
        assert!(!abi4.contains(AccessFs::ResolveUnix));
        let abi5 = handled_access(5);
        assert!(abi5.contains(AccessFs::IoctlDev));
        assert_eq!(abi5, required_fs_access() | AccessFs::IoctlDev);
    }

    #[test]
    fn scratch_rules_allow_writes_but_not_device_nodes_sockets_or_device_ioctls() {
        let access = scratch_access();
        for right in [
            AccessFs::Execute,
            AccessFs::WriteFile,
            AccessFs::ReadFile,
            AccessFs::ReadDir,
            AccessFs::RemoveDir,
            AccessFs::RemoveFile,
            AccessFs::MakeDir,
            AccessFs::MakeReg,
            AccessFs::MakeSym,
            AccessFs::MakeFifo,
            AccessFs::Refer,
            AccessFs::Truncate,
        ] {
            assert!(
                access.contains(right),
                "{right:?} must be allowed in scratch"
            );
        }
        for right in [
            AccessFs::MakeChar,
            AccessFs::MakeBlock,
            AccessFs::MakeSock,
            AccessFs::IoctlDev,
            AccessFs::ResolveUnix,
        ] {
            assert!(
                !access.contains(right),
                "{right:?} must be refused in scratch"
            );
        }
    }

    #[test]
    fn planned_rules_grant_only_the_approved_paths() {
        let scratch = scratch(Path::new("/srv/ci"));
        let rules = planned_rules(&scratch, 5, exists_all);
        let by_path = |path: &str| {
            rules
                .iter()
                .find(|r| r.path == Path::new(path))
                .unwrap_or_else(|| panic!("no rule for {path}"))
                .access
        };
        assert_eq!(
            rules.len(),
            TOOLCHAIN_PATHS.len() + 1 + INERT_DEVICES.len() + 3
        );
        for path in TOOLCHAIN_PATHS {
            let access = by_path(path);
            assert!(access.contains(AccessFs::Execute), "{path}");
            assert!(access.contains(AccessFs::ReadFile), "{path}");
            assert!(access.contains(AccessFs::ReadDir), "{path}");
            assert!(
                !access.contains(AccessFs::WriteFile),
                "{path} must stay read-only"
            );
            assert!(!access.contains(AccessFs::RemoveFile), "{path}");
            assert!(!access.contains(AccessFs::Truncate), "{path}");
        }
        let etc = by_path(CONFIG_PATH);
        assert_eq!(etc, AccessFs::ReadFile | AccessFs::ReadDir);
        for device in INERT_DEVICES {
            assert_eq!(by_path(device), device_access(5), "{device}");
        }
        for dir in scratch.dirs() {
            assert_eq!(by_path(&dir.to_string_lossy()), scratch_access());
        }
        for forbidden in [
            "/",
            "/data",
            "/home",
            "/root",
            "/run",
            "/proc",
            "/sys",
            "/var",
            "/dev",
            "/dev/mem",
            "/dev/tty",
            "/backup",
            "/artifacts",
            "/inboxes",
            "/config",
            "/srv",
        ] {
            assert!(
                rules.iter().all(|r| r.path != Path::new(forbidden)),
                "{forbidden} must have no rule"
            );
        }
    }

    #[test]
    fn optional_toolchain_paths_are_skipped_when_absent() {
        let scratch = scratch(Path::new("/srv/ci"));
        let rules = planned_rules(&scratch, 4, |p| p != Path::new("/opt"));
        assert!(rules.iter().all(|r| r.path != Path::new("/opt")));
        assert!(rules.iter().any(|r| r.path == Path::new("/usr")));
    }

    #[test]
    fn kernel_accepts_the_ruleset_with_hard_requirement() {
        let root = temp_dir("landlock-policy");
        let run = make_run_dirs(&root);
        let abi = crate::sandbox::probe::SandboxCapabilities::probe()
            .landlock_abi
            .unwrap();
        assert!(abi >= 4, "this host must support Landlock ABI 4");
        let ruleset = build_ruleset(&run, abi);
        assert!(ruleset.is_ok(), "{ruleset:?}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// Isolated Landlock validation: the kernel must enforce the prepared
    /// ruleset in a forked child, refusing a path without a rule and allowing
    /// the run's directory. This does not validate the launcher or seccomp.
    #[test]
    fn kernel_enforces_the_ruleset_in_a_child() {
        let root = temp_dir("landlock-enforce");
        let run = make_run_dirs(&root);
        let secret = root.join("control-plane-secret");
        fs::write(&secret, b"token").unwrap();
        let allowed = run.tmp.join("note");
        fs::write(&allowed, b"ok").unwrap();
        let abi = crate::sandbox::probe::SandboxCapabilities::probe()
            .landlock_abi
            .unwrap();
        let ruleset = build_ruleset(&run, abi).expect("ruleset");
        let secret_path = std::ffi::CString::new(secret.as_os_str().as_encoded_bytes()).unwrap();
        let allowed_path = std::ffi::CString::new(allowed.as_os_str().as_encoded_bytes()).unwrap();
        let verdict = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => {
                    if enforce(ruleset).is_err() {
                        libc::_exit(2);
                    }
                    let denied = libc::open(secret_path.as_ptr(), libc::O_RDONLY) == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES);
                    let granted = libc::open(allowed_path.as_ptr(), libc::O_RDONLY) >= 0;
                    libc::_exit(i32::from(!(denied && granted)))
                }
                pid => pid,
            }
        };
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(verdict, &mut status, 0) }, verdict);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child status {status}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn building_fails_closed_without_a_scratch_directory() {
        let root = crate::sandbox::prototype::test_support::temp_dir("landlock-policy-missing");
        fs::create_dir_all(&root).unwrap();
        let abi = crate::sandbox::probe::SandboxCapabilities::probe()
            .landlock_abi
            .unwrap_or(4);
        let error = build_ruleset(&Scratch::under(&root, "run"), abi).unwrap_err();
        assert!(error.contains("run directory is missing"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn building_fails_closed_below_the_minimum_abi() {
        let root = crate::sandbox::prototype::test_support::temp_dir("landlock-policy-abi");
        fs::create_dir_all(&root).unwrap();
        let error = build_ruleset(&Scratch::under(&root, "run"), 3).unwrap_err();
        assert!(error.contains("below the required"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn run_directories_are_subdirectories_of_the_parents() {
        let run = Scratch::under(Path::new("/srv/ci"), "200042");
        assert_eq!(run.workspace, Path::new("/srv/ci/workspace/200042"));
        assert_eq!(run.home, Path::new("/srv/ci/ci-home/200042"));
        assert_eq!(run.tmp, Path::new("/srv/ci/tmp/200042"));
        assert_eq!(
            Scratch::parents(Path::new("/srv/ci")),
            [
                PathBuf::from("/srv/ci/workspace"),
                PathBuf::from("/srv/ci/ci-home"),
                PathBuf::from("/srv/ci/tmp")
            ]
        );
    }

    #[test]
    fn a_symlinked_run_directory_never_becomes_a_rule() {
        let root = temp_dir("landlock-symlink");
        let decoy = temp_dir("landlock-symlink-decoy");
        let run = make_run_dirs(&root);
        fs::remove_dir(&run.tmp).unwrap();
        std::os::unix::fs::symlink(&decoy, &run.tmp).unwrap();
        let abi = crate::sandbox::probe::SandboxCapabilities::probe()
            .landlock_abi
            .unwrap_or(4);
        let error = build_ruleset(&run, abi).unwrap_err();
        assert!(error.contains("run directory is missing"), "{error}");
        assert!(decoy.read_dir().unwrap().next().is_none());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&decoy).unwrap();
    }
}
