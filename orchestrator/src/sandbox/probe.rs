//! Internal capability probe for the self-contained CI sandbox.
//!
//! The probe answers one question: can this process launch the Landlock, seccomp
//! and unique-identity confinement on the running kernel? It never applies
//! confinement or changes the caller's descriptors or subreaper setting.
//! Syscall checks that simulate launcher setup use short-lived children.
//!
//! Landlock reference: https://docs.kernel.org/userspace-api/landlock.html
//! Crate reference: https://docs.rs/landlock/0.4.8/landlock/

use std::os::fd::OwnedFd;
use std::{fs, io};

use landlock::{Access, AccessFs, BitFlags, CompatLevel, Compatible, Ruleset, RulesetAttr};

/// Minimum Landlock ABI for CI: Linux 6.7 adds filesystem truncation, which is
/// required so that `truncate(2)`, `ftruncate(2)` and `O_TRUNC` are restricted.
/// Network restrictions of ABI 4 are not relied upon; seccomp denies networking.
pub const REQUIRED_LANDLOCK_ABI: u32 = 4;

/// What a launch needs from the host before any untrusted code may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requirements {
    /// Minimum Landlock ABI version.
    pub min_landlock_abi: u32,
    /// The launcher must be able to switch to a fresh non-root UID/GID and
    /// signal it afterwards. Both launcher modes need the same kernel checks.
    pub identity_drop: bool,
}

/// Requirements of the CI sandbox. There is deliberately no way to lower them.
pub const CI_REQUIREMENTS: Requirements = Requirements {
    min_landlock_abi: REQUIRED_LANDLOCK_ABI,
    identity_drop: true,
};

#[cfg(test)]
pub(super) const POLICY_ONLY_REQUIREMENTS: Requirements = Requirements {
    identity_drop: false,
    ..CI_REQUIREMENTS
};

/// Both descriptor cleanup stages use the plain closing operation.
pub(super) const CLOSE_RANGE_FLAGS: libc::c_uint = 0;

/// Privileges of the probing process, read from `/proc/self/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Privileges {
    pub euid: u32,
    pub egid: u32,
    pub can_setgid: bool,
    pub can_setuid: bool,
    pub can_signal_other_users: bool,
}

/// Kernel and privilege facts of the running host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCapabilities {
    /// Landlock ABI version, `None` when the kernel does not implement it.
    pub landlock_abi: Option<u32>,
    /// The kernel accepted a ruleset that handles every required access right.
    pub ruleset_accepted: bool,
    /// The kernel supports seccomp filters.
    pub seccomp_filters: bool,
    /// The kernel accepts `close_range` with the launcher's flags.
    pub close_range: Result<(), String>,
    /// A launcher child can become a subreaper.
    pub child_subreaper: Result<(), String>,
    /// The launcher's procfs children listing can be read and parsed.
    pub proc_children: Result<(), String>,
    /// Privileges of this process; `None` when `/proc/self/status` is
    /// unreadable or malformed.
    pub privileges: Option<Privileges>,
}

/// Every filesystem access right of Landlock ABI 4. Handling all of them makes
/// the ruleset a complete allowlist for open, read, write, execute, list,
/// create, remove, link, rename and truncate.
pub fn required_fs_access() -> BitFlags<AccessFs> {
    AccessFs::from_all(landlock::ABI::V4)
}

impl SandboxCapabilities {
    /// Collects capabilities before launch. A failed check is recorded in the
    /// result; the caller is never confined or made a subreaper.
    pub fn probe() -> Self {
        Self {
            landlock_abi: landlock_abi(),
            ruleset_accepted: ruleset_accepted(),
            seccomp_filters: unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) != -1 },
            close_range: probe_close_range(),
            child_subreaper: probe_child_subreaper(),
            proc_children: children_of_leader()
                .map(|_| ())
                .map_err(|e| format!("cannot read or parse /proc/<pid>/task/<pid>/children: {e}")),
            privileges: read_privileges(),
        }
    }

    /// Returns the reasons this host cannot run the sandbox, or an empty list
    /// when it can. Every missing fact is a reason: the probe fails closed.
    pub fn shortfalls(&self, requirements: Requirements) -> Vec<String> {
        let mut reasons = Vec::new();
        match self.landlock_abi {
            Some(abi) if abi >= requirements.min_landlock_abi => {}
            Some(abi) => reasons.push(format!(
                "Landlock ABI {abi} is below the required {}",
                requirements.min_landlock_abi
            )),
            None => reasons.push("Landlock is not available in the running kernel".to_string()),
        }
        if !self.ruleset_accepted {
            reasons.push(
                "the kernel rejected a Landlock ruleset handling the required access rights"
                    .to_string(),
            );
        }
        if !self.seccomp_filters {
            reasons.push("seccomp filters are not available".to_string());
        }
        for check in [
            &self.close_range,
            &self.child_subreaper,
            &self.proc_children,
        ] {
            if let Err(reason) = check {
                reasons.push(reason.clone());
            }
        }
        if requirements.identity_drop {
            match self.privileges {
                None => reasons.push(
                    "process privileges are unknown (/proc/self/status is unreadable or malformed)"
                        .into(),
                ),
                Some(p) => {
                    if !p.can_setuid || !p.can_setgid {
                        reasons.push(
                            "missing CAP_SETUID or CAP_SETGID to switch to a run identity"
                                .to_string(),
                        );
                    }
                    if !p.can_signal_other_users {
                        reasons.push("missing CAP_KILL to terminate run processes".to_string());
                    }
                }
            }
        }
        reasons
    }

    /// Fails closed when any requirement is unmet.
    pub fn require(&self, requirements: Requirements) -> Result<(), Vec<String>> {
        let reasons = self.shortfalls(requirements);
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(reasons)
        }
    }
}

pub(super) fn landlock_abi() -> Option<u32> {
    // `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` returns
    // the ABI version of the running kernel; the crate keeps its own probe
    // private, so the probe issues the documented read-only call directly.
    // Value of LANDLOCK_CREATE_RULESET_VERSION from the kernel UAPI
    // (`include/uapi/linux/landlock.h`).
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    u32::try_from(version).ok()
}

fn probe_close_range() -> Result<(), String> {
    // Both endpoints are unsigned, but a valid Linux descriptor must fit in
    // a signed int. This valid, empty range cannot touch any caller descriptor.
    probe_in_child(
        &format!("close_range with flags={CLOSE_RANGE_FLAGS}"),
        || unsafe {
            libc::syscall(
                libc::SYS_close_range,
                libc::c_uint::MAX,
                libc::c_uint::MAX,
                CLOSE_RANGE_FLAGS,
            ) == 0
        },
    )
}

fn probe_child_subreaper() -> Result<(), String> {
    // Exercise SET itself (a syscall policy may allow GET but refuse SET).
    probe_in_child("PR_SET_CHILD_SUBREAPER", || unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0
    })
}

/// Runs a syscall without modifying the caller or exposing it to SIGSYS from
/// that syscall. The check must only invoke libc and report syscall success.
fn probe_in_child(operation: &str, check: fn() -> bool) -> Result<(), String> {
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!(
            "cannot fork for the {operation} check: {}",
            io::Error::last_os_error()
        ));
    }
    if pid == 0 {
        // Linux's standard errno values fit in an exit status. Reserve 255
        // for a failure whose errno cannot be carried that way.
        let status = if check() {
            0
        } else {
            io::Error::last_os_error()
                .raw_os_error()
                .filter(|errno| (1..255).contains(errno))
                .unwrap_or(255)
        };
        unsafe { libc::_exit(status) }
    }
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(format!("cannot wait for the {operation} check: {error}"));
        }
    }
    if libc::WIFEXITED(status) {
        match libc::WEXITSTATUS(status) {
            0 => Ok(()),
            255 => Err(format!("{operation} failed in the probe child")),
            errno => Err(format!(
                "{operation} failed in the probe child: {}",
                io::Error::from_raw_os_error(errno)
            )),
        }
    } else if libc::WIFSIGNALED(status) {
        Err(format!(
            "{operation} check was killed by signal {}",
            libc::WTERMSIG(status)
        ))
    } else {
        Err(format!(
            "{operation} check returned an unexpected wait status"
        ))
    }
}

/// Direct children of the process's thread-group leader (the launcher task).
pub(super) fn children_of_leader() -> io::Result<Vec<libc::pid_t>> {
    let me = std::process::id();
    parse_children(&fs::read_to_string(format!(
        "/proc/{me}/task/{me}/children"
    ))?)
}

fn parse_children(text: &str) -> io::Result<Vec<libc::pid_t>> {
    text.split_ascii_whitespace()
        .map(|pid| {
            pid.parse::<libc::pid_t>()
                .ok()
                .filter(|&value| value > 0 && pid.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid child PID"))
        })
        .collect()
}

fn ruleset_accepted() -> bool {
    fn create() -> Result<OwnedFd, landlock::RulesetError> {
        let ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(required_fs_access())?
            .create()?;
        Ok(Option::<OwnedFd>::from(ruleset).expect("a created ruleset always owns a descriptor"))
    }
    // Only creates the descriptor and drops it: nothing is enforced here.
    create().is_ok()
}

fn read_privileges() -> Option<Privileges> {
    parse_privileges(&fs::read_to_string("/proc/self/status").ok()?)
}

/// Parses `/proc/<pid>/status`. `Uid:` and `Gid:` are decimal and list the
/// real, effective, saved and filesystem IDs; the effective ID is the second
/// field. `CapEff:` is printed by the kernel in hexadecimal. A missing or
/// malformed field yields `None`, so the caller fails closed.
fn parse_privileges(status: &str) -> Option<Privileges> {
    // Bits from the kernel UAPI (`include/uapi/linux/capability.h`).
    const CAP_KILL: u32 = 5;
    const CAP_SETGID: u32 = 6;
    const CAP_SETUID: u32 = 7;
    // The kernel writes `<key>:\t<value>`; the value never starts with
    // anything but a single tab.
    let field = |prefix: &str| -> Option<&str> {
        let rest = status.lines().find_map(|line| line.strip_prefix(prefix))?;
        rest.strip_prefix('\t')
    };
    // `<key>:\t<real>\t<effective>\t<saved>\t<filesystem>`: four tab-separated
    // decimal fields, each of which must parse.
    let ids = |prefix: &str| -> Option<u32> {
        let mut fields = field(prefix)?.split('\t');
        let mut ids = [0u64; 4];
        for slot in &mut ids {
            *slot = fields.next()?.parse().ok()?;
        }
        if fields.next().is_some() {
            return None;
        }
        u32::try_from(ids[1]).ok()
    };
    let effective = u64::from_str_radix(field("CapEff:")?.trim_end(), 16).ok()?;
    Some(Privileges {
        euid: ids("Uid:")?,
        egid: ids("Gid:")?,
        can_setgid: effective & (1 << CAP_SETGID) != 0,
        can_setuid: effective & (1 << CAP_SETUID) != 0,
        can_signal_other_users: effective & (1 << CAP_KILL) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fully_capable(abi: u32) -> SandboxCapabilities {
        SandboxCapabilities {
            landlock_abi: Some(abi),
            ruleset_accepted: true,
            seccomp_filters: true,
            close_range: Ok(()),
            child_subreaper: Ok(()),
            proc_children: Ok(()),
            privileges: Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: true,
                can_signal_other_users: true,
            }),
        }
    }

    #[test]
    fn required_access_covers_every_abi_four_right() {
        let access = required_fs_access();
        for right in [
            AccessFs::Execute,
            AccessFs::WriteFile,
            AccessFs::ReadFile,
            AccessFs::ReadDir,
            AccessFs::RemoveDir,
            AccessFs::RemoveFile,
            AccessFs::MakeChar,
            AccessFs::MakeDir,
            AccessFs::MakeReg,
            AccessFs::MakeSock,
            AccessFs::MakeFifo,
            AccessFs::MakeBlock,
            AccessFs::MakeSym,
            AccessFs::Refer,
            AccessFs::Truncate,
        ] {
            assert!(access.contains(right), "{right:?} must be handled");
        }
        assert!(!access.contains(AccessFs::IoctlDev));
        assert!(!access.contains(AccessFs::ResolveUnix));
    }

    #[test]
    fn accepts_a_host_that_meets_every_requirement() {
        assert_eq!(
            fully_capable(REQUIRED_LANDLOCK_ABI).require(CI_REQUIREMENTS),
            Ok(())
        );
    }

    #[test]
    fn rejects_an_abi_below_the_minimum() {
        let reasons = fully_capable(REQUIRED_LANDLOCK_ABI - 1).shortfalls(CI_REQUIREMENTS);
        assert_eq!(
            reasons,
            vec!["Landlock ABI 3 is below the required 4".to_string()]
        );
    }

    #[test]
    fn rejects_a_kernel_without_landlock() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.landlock_abi = None;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn rejects_a_kernel_that_refuses_the_required_ruleset() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.ruleset_accepted = false;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn rejects_a_host_without_seccomp() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.seccomp_filters = false;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn both_launcher_modes_report_each_missing_launcher_capability() {
        for requirements in [CI_REQUIREMENTS, POLICY_ONLY_REQUIREMENTS] {
            let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
            caps.close_range = Err("close_range rejected flags=0".into());
            caps.child_subreaper = Err("PR_SET_CHILD_SUBREAPER was refused".into());
            caps.proc_children = Err("cannot read launcher proc children".into());
            assert_eq!(
                caps.require(requirements).unwrap_err(),
                [
                    "close_range rejected flags=0",
                    "PR_SET_CHILD_SUBREAPER was refused",
                    "cannot read launcher proc children",
                ]
            );
        }
    }

    #[test]
    fn close_range_checks_the_launchers_flags_without_changing_a_caller_descriptor() {
        use std::os::fd::AsRawFd;

        let file = fs::File::open("/dev/null").unwrap();
        let flags = || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        let before = flags();
        assert!(before >= 0);
        assert_eq!(CLOSE_RANGE_FLAGS, 0);
        assert_eq!(probe_close_range(), Ok(()));
        assert_eq!(flags(), before);
    }

    #[test]
    fn subreaper_probe_leaves_the_callers_setting_unchanged() {
        fn setting() -> libc::c_int {
            let mut value: libc::c_int = -1;
            assert_eq!(
                unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut value, 0, 0, 0) },
                0
            );
            value
        }

        let before = setting();
        assert_eq!(probe_child_subreaper(), Ok(()));
        assert_eq!(setting(), before);
    }

    #[test]
    fn failed_child_syscall_reports_the_operation_and_errno() {
        assert_eq!(
            probe_in_child("descriptor query", || unsafe {
                libc::fcntl(-1, libc::F_GETFD) != -1
            }),
            Err(format!(
                "descriptor query failed in the probe child: {}",
                io::Error::from_raw_os_error(libc::EBADF)
            ))
        );
    }

    #[test]
    fn children_listing_accepts_empty_and_positive_pids() {
        assert_eq!(parse_children("").unwrap(), [] as [libc::pid_t; 0]);
        assert_eq!(parse_children("1 42 100 \n").unwrap(), [1, 42, 100]);
    }

    #[test]
    fn launcher_proc_children_is_readable_and_parseable_on_the_running_host() {
        assert_eq!(SandboxCapabilities::probe().proc_children, Ok(()));
    }

    #[test]
    fn children_listing_rejects_malformed_or_nonpositive_pids() {
        for text in ["1 invalid", "1 0", "1 -2", "1 +2", "1 2147483648"] {
            assert_eq!(
                parse_children(text).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "accepted or misclassified {text:?}"
            );
        }
    }

    #[test]
    fn rejects_a_host_without_identity_privileges() {
        for privileges in [
            None,
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: false,
                can_setgid: true,
                can_signal_other_users: true,
            }),
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: false,
                can_signal_other_users: true,
            }),
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: true,
                can_signal_other_users: false,
            }),
        ] {
            let caps = SandboxCapabilities {
                privileges,
                ..fully_capable(REQUIRED_LANDLOCK_ABI)
            };
            assert!(caps.require(CI_REQUIREMENTS).is_err(), "{privileges:?}");
        }
    }

    /// Exact kernel layout of a root status, with tab separators.
    const ROOT_STATUS: &str =
        "Name:\tbash\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n";

    #[test]
    fn parses_the_kernel_format_of_a_root_status() {
        let privileges = parse_privileges(ROOT_STATUS).expect("root status parses");
        assert_eq!(privileges.euid, 0);
        assert_eq!(privileges.egid, 0);
        assert!(privileges.can_setuid);
        assert!(privileges.can_setgid);
        assert!(privileges.can_signal_other_users);
    }

    #[test]
    fn parses_an_all_zero_capability_set_as_unprivileged() {
        let privileges = parse_privileges(
            "Uid:\t1000\t1001\t1000\t1000\nGid:\t100\t101\t100\t100\nCapEff:\t0000000000000000\n",
        )
        .expect("status parses");
        assert_eq!(privileges.euid, 1001);
        assert_eq!(privileges.egid, 101);
        assert!(!privileges.can_setuid);
        assert!(!privileges.can_setgid);
        assert!(!privileges.can_signal_other_users);
    }

    /// Hexadecimal digits that are also decimal digits must be read in base
    /// 16: 0x202 (CAP_DAC_OVERRIDE, CAP_LINUX_IMMUTABLE) has no CAP_SETUID,
    /// CAP_SETGID or CAP_KILL.
    #[test]
    fn reads_capabilities_in_hexadecimal_not_decimal() {
        let privileges =
            parse_privileges("Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000202\n")
                .expect("status parses");
        assert!(!privileges.can_setuid);
        assert!(!privileges.can_setgid);
        assert!(!privileges.can_signal_other_users);
        // The same bits with CAP_SETGID (bit 6), CAP_SETUID (bit 7) and
        // CAP_KILL (bit 5) set: 0x2e4.
        let privileges =
            parse_privileges("Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t00000000000002e4\n")
                .expect("status parses");
        assert!(
            privileges.can_setuid && privileges.can_setgid && privileges.can_signal_other_users
        );
    }

    /// A missing or malformed field fails closed instead of guessing.
    #[test]
    fn malformed_or_missing_privilege_fields_fail_closed() {
        for status in [
            "",
            "Name:\tbash\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
            "Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n",
            "CapEff:\t000001ffffffffff\nGid:\t0\t0\t0\t0\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\tnot-a-number\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\tzzzzzzzzzzzzzzzz\n",
            "Uid:\t\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000000\n",
            "Uid:\t0\t4294967296\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000000\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\tx\t0\t0\nCapEff:\t0000000000000000\n",
        ] {
            assert!(parse_privileges(status).is_none(), "accepted {status:?}");
        }
        let caps = SandboxCapabilities {
            privileges: None,
            ..fully_capable(REQUIRED_LANDLOCK_ABI)
        };
        let reasons = caps.shortfalls(CI_REQUIREMENTS);
        assert_eq!(
            reasons,
            vec![
                "process privileges are unknown (/proc/self/status is unreadable or malformed)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn kernel_facts_are_consistent_on_the_running_host() {
        let caps = SandboxCapabilities::probe();
        let kernel_ok = caps
            .landlock_abi
            .is_some_and(|abi| abi >= REQUIRED_LANDLOCK_ABI)
            && caps.ruleset_accepted
            && caps.seccomp_filters
            && caps.close_range.is_ok()
            && caps.child_subreaper.is_ok()
            && caps.proc_children.is_ok();
        // Without the identity requirement only kernel facts matter, so the
        // verdict must match them exactly.
        assert_eq!(
            caps.shortfalls(POLICY_ONLY_REQUIREMENTS).is_empty(),
            kernel_ok
        );
        if kernel_ok && caps.privileges.is_some() {
            let remaining: Vec<String> = caps
                .shortfalls(CI_REQUIREMENTS)
                .into_iter()
                .filter(|r| !r.contains("CAP_"))
                .collect();
            assert!(remaining.is_empty(), "{remaining:?}");
        }
    }
}
